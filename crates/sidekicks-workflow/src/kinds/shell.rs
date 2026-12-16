//! A command's shell syntax comes from the author. Its evaluated values travel separately.

use futures::future::BoxFuture;
use secrecy::SecretString;
use serde_json::{Value, json};
use sidekicks_contracts::session::controls::methods::PermissionLevel;
use sidekicks_contracts::workflow::definition::item::WorkflowItem;
use sidekicks_std::file::real_location::resolve_real_path;

use super::items::{data_item, failed, text};
use super::{COMMAND_PARAM, NodeExecutor, NodeKind, StepContext, StepFailure, StepOutcome};
use crate::engine::ports::{StepCommand, StepProcessEnd};

struct RunCommand;

/// The command kind, with sensitive values confined to the environment.
pub(super) fn developer_shell() -> NodeKind {
    NodeKind {
        spec: serde_json::from_value(json!({
            "kind": "developer.shell", "version": 1, "category": "developer",
            "displayName": "Run a command", "description": "Run a command in the working folder.",
            "icon": "terminal",
            "params": [
                { "id": COMMAND_PARAM, "label": "Command", "type": "text", "required": true },
                working_directory_parameter(),
                { "id": "timeoutMs", "label": "Timeout (ms)", "type": "number" },
                { "id": "environment", "label": "Environment", "type": "collection",
                  "multiple": true, "fields": [
                    { "id": "name", "label": "Name", "type": "string", "required": true },
                    { "id": "value", "label": "Value", "type": "string", "sensitive": true }
                  ] }
            ],
            "inputs": [{ "type": "main", "id": "inputs/main/0", "label": "In" }],
            "outputs": [{ "type": "main", "id": "outputs/main/0", "label": "Out" }],
            "outputsDeriveFromParams": false,
            "capabilities": {
                "cancelable": true, "resumable": false, "sideEffects": "local", "repository": false,
                "sandbox": {}
            }
        }))
        .expect("the command kind's spec reads"),
        shell_line_param: Some(COMMAND_PARAM),
        loop_output: None,
        executor: Box::new(RunCommand),
    }
}

impl NodeExecutor for RunCommand {
    fn execute<'step>(
        &'step self,
        context: &'step StepContext,
        _inputs: Vec<Vec<WorkflowItem>>,
    ) -> BoxFuture<'step, Result<StepOutcome, StepFailure>> {
        Box::pin(async move {
            let result = context.require_success(run(context, "").await?)?;
            Ok(StepOutcome::Outputs(vec![vec![data_item(process_output(
                context, &result,
            ))]]))
        })
    }
}

/// The starting folder for a command, relative to the run or absolute.
pub(super) fn working_directory_parameter() -> Value {
    json!({"id":"workingDirectory","label":"Working directory","type":"path",
        "required":true,"default":"."})
}

/// Reports a successful command and streams its standard output into the step log.
pub(super) fn process_output(context: &StepContext, result: &StepProcessEnd) -> Value {
    let stdout = String::from_utf8_lossy(&result.stdout);
    for line in stdout.lines() {
        context.write_log(line);
    }
    json!({"stdout":stdout, "stderr":String::from_utf8_lossy(&result.stderr), "exitCode":0})
}

/// Resolves the command and its fills in one evaluation. Only a subfolder can narrow a sandbox.
pub(super) async fn run(
    context: &StepContext,
    default_command: &str,
) -> Result<StepProcessEnd, StepFailure> {
    let (params, fills) = context.item_params_and_fills(0).await.map_err(failed)?;
    let template = text(&params, COMMAND_PARAM, default_command)?;
    if template.trim().is_empty() {
        return Err(failed("A command is required."));
    }
    let directory = text(&params, "workingDirectory", ".")?;
    if directory.trim().is_empty() {
        return Err(failed("A working directory is required."));
    }
    let working_folder = if directory == "." {
        context.working_folder.clone()
    } else {
        let folder = resolve_real_path(&context.working_folder.join(directory))
            .await
            .map_err(failed)?;
        if context.permission_level == PermissionLevel::Sandboxed
            && !folder.starts_with(
                resolve_real_path(&context.working_folder)
                    .await
                    .map_err(failed)?,
            )
        {
            return Err(failed(
                "The working directory must be inside the run’s folder in Sandboxed mode.",
            ));
        }
        folder
    };
    let mut environment = Vec::new();
    if let Some(rows) = params.get("environment") {
        let rows = rows
            .as_array()
            .ok_or_else(|| failed("The environment must be a list."))?;
        for (index, row) in rows.iter().enumerate() {
            let name = row["name"]
                .as_str()
                .ok_or_else(|| failed("A variable needs a name."))?;
            let path = format!("environment[{index}].value");
            let value = match context
                .secrets
                .iter()
                .find(|secret| secret.parameter == path)
            {
                Some(secret) => secret.value.clone(),
                None => SecretString::from(
                    row.get("value")
                        .map_or(Some(""), Value::as_str)
                        .ok_or_else(|| failed("A variable's value must be text."))?,
                ),
            };
            environment.push((name.to_owned(), value));
        }
    }
    let timeout_ms = super::step_context::read_step_timeout(params.get("timeoutMs"))?;
    context
        .launch_process_in(
            working_folder,
            StepCommand::Shell {
                template: template.to_owned(),
                fills,
            },
            None,
            environment,
            timeout_ms,
        )
        .await
}
