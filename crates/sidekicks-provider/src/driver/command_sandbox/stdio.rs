//! A recorded sandbox launcher with its pipes left open. The server's private command
//! arrives only after the launcher has entered the sandbox.

use std::io;
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use sidekicks_platforms::{ChildEnd, ChildExit, ChildTree, PathRules, Spawner, read_child_exit};
use tokio::io::AsyncWriteExt as _;
use tokio::process::{ChildStderr, ChildStdin, ChildStdout};
use tokio::sync::watch;
use tokio::task::JoinHandle;

use super::{LOGIN_VARIABLES, SandboxCommand, SandboxInput, SandboxRequest, StepCommands};
use crate::child_ending::ChildEnds;
use crate::driver::child_records::{DaemonChildRecords, spawn_recorded_child};
use crate::run::posture::CredentialDenyPath;

/// The helper the provider runs as the first process inside the sandbox.
pub const STDIO_SERVER_MODE: &str = "mcp-stdio";

/// Applies the entry inside the sandbox. Preserve the launcher's proxy, nonce and scratch
/// variables while allowing a server to set its own login values, including its search path.
pub fn apply_server_environment(
    command: &mut std::process::Command,
    environment: Vec<(String, String)>,
) {
    command
        .envs(environment)
        .envs(std::env::vars_os().filter(|(name, _)| {
            !name.to_str().is_some_and(|name| {
                LOGIN_VARIABLES.contains(&PathRules::NATIVE.environment_name_key(name).as_ref())
            })
        }));
}

/// The workflow's sandbox in the place where its tool server runs.
#[derive(Serialize, Deserialize)]
pub struct StdioSandbox {
    /// The run's writable root, independent of any directory in the server's entry.
    pub working_folder: PathBuf,
    /// The distribution's provider override, absent on a native start.
    pub guest_command: Option<String>,
    /// The protected locations on the machine running the server.
    pub deny_paths: Vec<CredentialDenyPath>,
    /// The personal profiles the driver resolved, in inheritance order.
    pub profiles: Vec<serde_json::Value>,
}

/// The server's pipes and process lifetime. Dropping the last stop handle ends the tree.
pub struct SandboxedChild {
    /// The launcher in the server's process namespace.
    pub(crate) process_id: u32,
    /// The input, kept open until the client closes the connection.
    pub input: ChildStdin,
    /// The server's replies.
    pub output: ChildStdout,
    /// The launcher and server's diagnostics.
    pub error: ChildStderr,
    /// End requests for the entire tree.
    pub ends: Arc<ChildEnds>,
    /// The child's exit after its descendants have ended.
    pub exit: JoinHandle<io::Result<ChildExit>>,
}

impl StdioSandbox {
    /// Starts the protected helper on the local spawner. A failed wrap or spawn refuses
    /// the server without starting its command.
    pub async fn launch(
        self,
        driver: &dyn StepCommands,
        spawner: &Spawner,
        records: &Arc<dyn DaemonChildRecords>,
    ) -> io::Result<SandboxedChild> {
        let scratch = tokio::task::spawn_blocking(tempfile::tempdir).await??;
        let SandboxCommand {
            mut command,
            input,
            overlay,
            lease,
        } = driver
            .sandbox_command(SandboxRequest {
                guest_command: self.guest_command,
                argv: vec![
                    std::env::current_exe()?.into_os_string(),
                    STDIO_SERVER_MODE.into(),
                ],
                working_folder: self.working_folder.clone(),
                temporary_folder: scratch.path().to_owned(),
                environment: Vec::new(),
                input: SandboxInput::Stdio {
                    deny_paths: self.deny_paths,
                    profiles: self.profiles,
                },
            })
            .await
            .map_err(io::Error::other)?;
        command
            .current_dir(self.working_folder)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let spawner = spawner.clone();
        let records = Arc::clone(records);
        // Once an intent is written, finish recording and install the reaper even if the
        // caller has stopped waiting. Dropping the returned handles then kills the tree.
        let mut server = tokio::spawn(async move {
            let mut recorded =
                spawn_recorded_child(&spawner, &records, command, None, move |command, nonce| {
                    if let Some(overlay) = overlay {
                        overlay(command, nonce);
                    }
                    Ok(())
                })
                .await?;
            let process_id = recorded.child.id().expect("the child was recorded by id");
            let input = recorded.child.stdin().take().expect("piped input");
            let output = recorded.child.stdout().take().expect("piped output");
            let error = recorded.child.stderr().take().expect("piped diagnostics");
            let (ends, asked) = ChildEnds::new();
            let exit = tokio::spawn(async move {
                let mut tree = ChildTree::from_process(recorded.child);
                let end = wait_for_end(&mut tree, asked).await;
                tree.end_tree().await?;
                recorded.record.retire().await;
                drop(lease);
                tokio::task::spawn_blocking(move || scratch.close()).await??;
                Ok(read_child_exit(&tree.wait().await?, end?))
            });
            Ok::<_, io::Error>(SandboxedChild {
                process_id,
                input,
                output,
                error,
                ends: Arc::new(ends),
                exit,
            })
        })
        .await??;
        if let Some(prefix) = input {
            server.input.write_all(&prefix).await?;
        }
        Ok(server)
    }
}

async fn wait_for_end(
    tree: &mut ChildTree,
    mut asked: watch::Receiver<Option<ChildEnd>>,
) -> io::Result<Option<ChildEnd>> {
    let mut end = None;
    loop {
        tokio::select! {
            result = tree.wait_for_exit() => return result.map(|()| end),
            changed = asked.changed() => {
                end = changed.ok().and_then(|()| *asked.borrow_and_update());
                if end != Some(ChildEnd::Stop) {
                    return Ok(Some(ChildEnd::Kill));
                }
                tree.ask_tree_to_stop().await?;
            }
        }
    }
}
