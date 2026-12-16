//! Helper commands run under the invoking account without opening the daemon socket.
//! Commands for events observed in the daemon use its recorded child processes.

use std::collections::BTreeMap;
use std::path::Path;
use std::process::Stdio;
use std::sync::Arc;

use serde_json::{Map, Value};
use sidekicks_contracts::agent::definition::AgentHooks;
use sidekicks_platforms::{
    ChildTree, Spawner, command_shell, shell_line_command, start_child_tree,
};
use sidekicks_provider::driver::child_records::{DaemonChildRecords, spawn_recorded_child};
use sidekicks_provider::port::agent_hook::matching_handlers;
use tokio::process::Command;
use tokio_util::sync::CancellationToken;

use super::Failure;
use super::handlers::{Event, OUTPUT_BYTES, block, read_answer};

/// Reads the private session file only for events naming a helper. A lead has no helper role.
pub(super) async fn run_helper(
    file: &Path,
    event: &str,
    input: &Map<String, Value>,
) -> Result<String, Failure> {
    let Some(role) = input.get("agent_type").and_then(Value::as_str) else {
        return Ok(String::new());
    };
    if !file.is_absolute() {
        return Err("The helper hook file must have an absolute path.".into());
    }
    let hooks: BTreeMap<String, AgentHooks> =
        serde_json::from_slice(&tokio::fs::read(file).await?)?;
    let Some(hooks) = hooks.get(role) else {
        return Ok(String::new());
    };
    let matches = matching_handlers(hooks, event, input)?;
    if matches.is_empty() {
        return Ok(String::new());
    }
    let spawner = Spawner::new(tokio::runtime::Handle::current())?;
    let working = std::env::current_dir()?;
    let invocation = Event {
        daemon: None,
        name: event,
        input,
        working_folder: &working,
        spawner: &spawner,
        cancel: CancellationToken::new(),
    };
    let answer = invocation.answer(&matches).await?;
    Ok(if answer.is_null() {
        String::new()
    } else {
        answer.to_string()
    })
}

/// The environment of a daemon-started command, stripped of the provider's credentials.
pub(super) struct Launch<'records> {
    /// Login environment after the provider credentials are stripped.
    pub(super) environment: &'records [(String, String)],
    /// Where each command receives its durable child record.
    pub(super) records: &'records Arc<dyn DaemonChildRecords>,
}

impl Event<'_> {
    /// Passes the original event only on standard input. A command returning status two
    /// blocks the operation with its standard error.
    pub(super) async fn command(
        &self,
        line: &str,
        args: Option<&[String]>,
        launch: Option<Launch<'_>>,
        cancel: &CancellationToken,
    ) -> Result<Value, Failure> {
        let mut command = if let Some(args) = args {
            let mut command = Command::new(line);
            command.args(args);
            command
        } else {
            shell_line_command(&command_shell()?, line)
        };
        command
            .current_dir(self.working_folder)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut input = serde_json::to_vec(self.input)?;
        input.push(b'\n');
        if cancel.is_cancelled() {
            return Err("The hook was canceled.".into());
        }
        let (mut child, record) = if let Some(launch) = launch {
            command
                .env_clear()
                .envs(launch.environment.iter().map(|(name, value)| (name, value)));
            let recorded =
                spawn_recorded_child(self.spawner, launch.records, command, None, |_, _| Ok(()))
                    .await?;
            (
                ChildTree::from_process(recorded.child),
                Some(recorded.record),
            )
        } else {
            let child = self
                .spawner
                .run(move || start_child_tree(command, std::process::id()))
                .await??;
            (child, None)
        };
        let output = tokio::select! {
            biased;
            () = cancel.cancelled() => None,
            output = child.read_output_until_exit(Some(input), OUTPUT_BYTES) => Some(output),
        };
        // Reap only once surviving children are ended, while the group id still belongs to us.
        child.end_tree().await?;
        if let Some(record) = record {
            record.retire().await;
        }
        let (stdout, stderr) = output.ok_or("The hook was canceled.")??;
        let status = child.wait().await?;
        if status.code() == Some(2) {
            let reason = String::from_utf8_lossy(&stderr);
            return Ok(block(self.name, reason.trim()));
        }
        if !status.success() {
            return Err(format!("The hook command failed ({status})").into());
        }
        read_answer(&stdout)
    }
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};

    use super::run_helper;

    #[tokio::test]
    async fn only_the_matching_helper_blocks_and_a_following_success_cannot_unblock_it() {
        let folder = tempfile::tempdir().unwrap();
        let file = folder.path().join("hooks.json");
        let hooks = json!({
            "reviewer": {"PreToolUse": [{"matcher":"Bash", "hooks":[
                {"type":"command", "command":"exit 2"},
                {"type":"command", "command":"exit 0"}
            ]}]}
        });
        std::fs::write(&file, hooks.to_string()).unwrap();
        let mut input = json!({"tool_name":"Bash"});
        for role in [None, Some("someone_else")] {
            if let Some(role) = role {
                input["agent_type"] = json!(role);
            }
            assert_eq!(
                run_helper(&file, "PreToolUse", input.as_object().unwrap())
                    .await
                    .unwrap(),
                ""
            );
        }
        input["agent_type"] = json!("reviewer");
        let answer = run_helper(&file, "PreToolUse", input.as_object().unwrap())
            .await
            .unwrap();
        let answer: Value = serde_json::from_str(&answer).unwrap();
        assert_eq!(answer["hookSpecificOutput"]["permissionDecision"], "deny");
        input["tool_name"] = json!("Read");
        assert_eq!(
            run_helper(&file, "PreToolUse", input.as_object().unwrap())
                .await
                .unwrap(),
            ""
        );
    }
}
