//! Agent commands run under the invoking account without opening the daemon socket.
//! Commands for events observed in the daemon use its recorded child processes.

use std::io;
use std::process::{ExitStatus, Stdio};

use serde_json::{Map, Value};
use sidekicks_platforms::{
    ChildTree, ChildTreeOutput, Spawner, command_shell, prepare_child_command, shell_line_command,
    start_child_tree,
};
use sidekicks_provider::driver::child_records::spawn_recorded_child;
use sidekicks_provider::port::agent_hook::{AgentCommand, matching_handlers};
use tokio::io::AsyncWriteExt as _;
use tokio::process::Command;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use super::Failure;
use super::handlers::{Event, HookContext, OUTPUT_BYTES, block, read_answer};

/// The final answer to a hook fired outside the daemon.
pub(super) enum FileAnswer {
    /// No matching command or a nonblocking failure on a shared row.
    Skip,
    /// A native command wrote to the provider's pipes.
    Exit(ExitStatus),
    /// The selected helper command completed within its own deadline.
    Completed(ChildTreeOutput),
    /// The helper failed before producing an answer. The provider applies the row policy.
    Failed(Failure),
}

/// Runs only the handler selected by the registered provider.
pub(super) async fn run_selected(
    selected: AgentCommand,
    event: &str,
    input: &Map<String, Value>,
    raw: &[u8],
) -> Result<FileAnswer, Failure> {
    let (hooks, shell, classify, blocks_failure) = match selected {
        AgentCommand::Handlers {
            hooks,
            shell,
            classify,
            blocks_failure,
        } => (hooks, shell, classify, blocks_failure),
        AgentCommand::Native(command) => {
            return run_native(*command, raw).await.map(FileAnswer::Exit);
        }
    };
    let matches = matching_handlers(&hooks, event, input)?;
    if matches.is_empty() {
        return Ok(FileAnswer::Skip);
    }
    let spawner = Spawner::new(tokio::runtime::Handle::current())?;
    let working = std::env::current_dir()?;
    let invocation = Event {
        context: HookContext::Local(shell),
        name: event,
        input,
        working_folder: &working,
        spawner: &spawner,
        cancel: CancellationToken::new(),
    };
    invocation
        .file_answer(&matches, raw, classify, blocks_failure)
        .await
}

// Keep the provider's process group and output pipes. Codex owns the command's deadline,
// cancellation and parsing. A child may decide without consuming all of standard input.
async fn run_native(mut command: Command, raw: &[u8]) -> Result<ExitStatus, Failure> {
    command
        .stdin(Stdio::piped())
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit());
    let spawner = Spawner::new(tokio::runtime::Handle::current())?;
    prepare_child_command(&mut command, std::process::id());
    command.kill_on_drop(true);
    let mut child = spawner.run(move || command.spawn()).await??;
    let mut stdin = child.stdin.take().ok_or("Missing agent hook input pipe.")?;
    let send = async {
        if let Err(error) = stdin.write_all(raw).await
            && error.kind() != io::ErrorKind::BrokenPipe
        {
            return Err(error);
        }
        drop(stdin);
        Ok(())
    };
    let status = tokio::select! {
        result = send => {
            result?;
            child.wait().await?
        }
        status = child.wait() => status?,
    };
    Ok(status)
}

impl Event<'_> {
    /// Passes the original event only on standard input. A deliberate denial carries
    /// the command's standard error as its explanation.
    pub(super) async fn command(
        &self,
        line: &str,
        args: Option<&[String]>,
        cancel: &CancellationToken,
        deadline: Instant,
    ) -> Result<Value, Failure> {
        let mut input = serde_json::to_vec(self.input)?;
        input.push(b'\n');
        let ChildTreeOutput {
            status,
            stdout,
            stderr,
        } = self
            .collect_command(line, args, cancel, deadline, input)
            .await?;
        if status.code() == Some(2) {
            let reason = String::from_utf8_lossy(&stderr);
            return Ok(block(self.name, reason.trim()));
        }
        if !status.success() {
            return Err(format!("The hook command failed ({status})").into());
        }
        read_answer(&stdout)
    }

    /// Buffer both streams until completion. A timed-out helper must not publish an
    /// incomplete decision when the handler's failure policy says to continue.
    pub(super) async fn collect_command(
        &self,
        line: &str,
        args: Option<&[String]>,
        cancel: &CancellationToken,
        deadline: Instant,
        input: Vec<u8>,
    ) -> Result<ChildTreeOutput, Failure> {
        let mut command = if let Some(args) = args {
            let mut command = Command::new(line);
            command.args(args);
            command
        } else {
            match self.context {
                HookContext::Local(shell) => shell(line),
                HookContext::Daemon(..) => shell_line_command(&command_shell()?, line),
            }
        };
        command
            .current_dir(self.working_folder)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        if cancel.is_cancelled() {
            return Err("The hook was canceled.".into());
        }
        let (mut child, record) = if let HookContext::Daemon(host, request) = self.context {
            command.env_clear().envs(
                request
                    .command_environment
                    .iter()
                    .map(|(name, value)| (name, value)),
            );
            let dispatch = host.dispatch(request, cancel, deadline);
            dispatch.check()?;
            let admission = dispatch.clone();
            let recorded = spawn_recorded_child(
                self.spawner,
                &host.records,
                command,
                None,
                Some(Box::pin(async move {
                    admission.verify().await.map_err(io::Error::other)
                })),
                move |_, _| dispatch.check().map_err(io::Error::other),
            )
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
        let status = child.wait().await?;
        let (stdout, stderr) = output.ok_or("The hook was canceled.")??;
        Ok(ChildTreeOutput {
            status,
            stdout,
            stderr,
        })
    }
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};
    use sidekicks_provider::port::agent_hook::AgentCommandScope;

    use super::{FileAnswer, run_selected};
    use crate::provider_table::PROVIDER_REGISTRATIONS;

    #[tokio::test]
    async fn only_the_matching_helper_blocks_and_a_following_success_cannot_unblock_it() {
        let folder = tempfile::tempdir().unwrap();
        let select = PROVIDER_REGISTRATIONS
            .iter()
            .find_map(|registration| registration.agent_command)
            .expect("a provider runs agent commands");
        let denial = json!({"hookSpecificOutput": {
            "hookEventName":"PreToolUse",
            "permissionDecision":"deny",
            "permissionDecisionReason":"blocked"
        }});
        let hooks = json!({
            "reviewer": {"PreToolUse": [{"matcher":"Bash", "hooks":[
                {"type":"command", "command":format!("echo '{denial}'")},
                {"type":"command", "command":"exit 0"}
            ]}]}
        });
        let bytes = serde_json::to_vec(&json!({"Helpers":hooks})).unwrap();
        let file = folder
            .path()
            .join(AgentCommandScope::Helpers.file_name(&bytes));
        std::fs::write(&file, bytes).unwrap();
        let mut input = json!({"hook_event_name":"PreToolUse","tool_name":"Bash"});
        for role in [None, Some("someone_else")] {
            if let Some(role) = role {
                input["agent_type"] = json!(role);
            }
            assert!(
                select(&file, "PreToolUse", input.as_object().unwrap())
                    .unwrap()
                    .is_none()
            );
        }
        input["agent_type"] = json!("reviewer");
        let invoke = async |input: &Value| {
            let members = input.as_object().unwrap();
            let matching = select(&file, "PreToolUse", members).unwrap().unwrap();
            match run_selected(matching, "PreToolUse", members, &[])
                .await
                .unwrap()
            {
                FileAnswer::Completed(output) => {
                    assert!(
                        output.status.success(),
                        "the helper exited with {}",
                        output.status
                    );
                    String::from_utf8(output.stdout).unwrap()
                }
                FileAnswer::Skip => String::new(),
                FileAnswer::Exit(status) => panic!("unexpected native command exit: {status}"),
                FileAnswer::Failed(error) => panic!("the matching command failed: {error}"),
            }
        };
        let answer: Value = serde_json::from_str(&invoke(&input).await).unwrap();
        assert_eq!(answer["hookSpecificOutput"]["permissionDecision"], "deny");
        input["tool_name"] = json!("Read");
        assert_eq!(invoke(&input).await, "");
    }
}
