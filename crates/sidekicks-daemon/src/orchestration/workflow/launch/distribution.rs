//! Only the guest knows the shell and its expansion rules. The host checks the resulting line
//! before the guest can spawn it. It also owns all redaction, including the process exit tail.

use futures::future::BoxFuture;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::place::WslPlace;
use sidekicks_ipc::domain_error::DomainError;
use sidekicks_platforms::{
    ChildExit, read_process_peak_bytes,
    wsl::{self, WslStream},
};
use sidekicks_workflow::engine::ports::{PortError, StepLaunch};
use sidekicks_workflow::runs::step_action::{
    StepAction, StepActionApproval, StepActionCheck, StepActionVerdict,
};
use sidekicks_workflow::secrets::redaction::RunRedaction;
use sidekicks_workflow::wsl::{Request, read_bytes};
use sidekicks_workspace::git::process::GitRunner;
use std::io;
use std::sync::Arc;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::sync::{mpsc, oneshot};
use tokio_util::sync::CancellationToken;

use super::{MachineSettingsFile, RawOutput, RunningProcess, StepLauncher};

#[derive(Serialize, Deserialize)]
enum Reply {
    Check {
        line: String,
        shown: String,
    },
    Started(Option<u64>),
    Ended {
        code: i64,
        number: Option<i32>,
        signal: Option<String>,
        stdout: usize,
        stderr: usize,
    },
    Failed {
        message: String,
        code: Option<RefusalCode>,
        detail: Option<Box<Map<String, Value>>>,
    },
}

impl Reply {
    async fn receive(stream: &mut WslStream, redaction: &RunRedaction) -> Result<Self, PortError> {
        let reply = stream.read_reply().await?;
        let Self::Failed {
            message,
            code,
            detail,
        } = reply
        else {
            return Ok(reply);
        };
        let message = redaction.scrub(&message).into_owned();
        if let Some(code) = code {
            let mut failure = DomainError::new(message, code);
            if let Some(detail) = detail {
                let mut fields = Value::Object(*detail);
                redaction.scrub_json(&mut fields);
                failure = failure.with_detail(fields);
            }
            Err(failure.into())
        } else {
            Err(message.into())
        }
    }

    fn failed(error: PortError) -> Self {
        match error.downcast::<DomainError>() {
            Ok(error) => Self::Failed {
                message: error.message,
                code: Some(error.code),
                detail: error.detail,
            },
            Err(error) => Self::Failed {
                message: error.to_string(),
                code: None,
                detail: None,
            },
        }
    }
}

impl StepLauncher {
    pub(super) async fn launch_in(
        &self,
        place: &WslPlace,
        settings: &MachineSettingsFile,
        launch: StepLaunch,
    ) -> Result<RunningProcess, PortError> {
        let cancel = launch.cancel.clone();
        let prepare = async {
            let guest_command = if let Some(provider) = &launch.provider {
                let settings = settings.read().await?.settings;
                sidekicks_provider::installation::command_override(
                    &settings.provider_command_paths,
                    provider,
                    launch.place.as_ref(),
                )
                .map(|path| path.as_str().to_owned())
            } else {
                None
            };
            let mut stream = wsl::open(&self.spawner, place, &Request::Launch).await?;
            stream.reply(&guest_command).await?;
            launch.send(&mut stream).await?;
            let mut reply = Reply::receive(&mut stream, &launch.redaction).await?;
            if let Reply::Check { line, shown } = reply {
                let action = StepAction::Command {
                    line,
                    shown_line: launch.redaction.scrub(&shown).into_owned(),
                };
                Self::approve(&launch, action).await?;
                stream.reply(&()).await?;
                reply = Reply::receive(&mut stream, &launch.redaction).await?;
            }
            let Reply::Started(peak) = reply else {
                return Err(PortError::from("Expected the process start."));
            };
            if let (Some(ticket), Some(bytes)) = (&launch.admission, peak) {
                ticket.observe_peak_bytes(bytes)?;
            }
            Ok(stream)
        };
        let stream = tokio::select! {
            ()=cancel.cancelled()=>return Err("The step was canceled before it started.".into()),
            result=prepare=>result?,
        };
        let cancel = cancel.child_token();
        let guard = cancel.clone().drop_guard();
        let redaction = launch.redaction;
        let task = tokio::spawn(receive_output(stream, cancel, Arc::clone(&redaction)));
        Ok(RunningProcess {
            process_id: None,
            task,
            guard,
            redaction,
        })
    }

    /// Reaps the guest child on cancellation or disconnection before releasing its sandbox.
    pub(in crate::orchestration::workflow) async fn serve(
        &self,
        git: &GitRunner,
        mut stream: WslStream,
    ) -> io::Result<()> {
        let cancel = CancellationToken::new();
        let _stop = cancel.clone().drop_guard();
        let result = self.serve_process(git, &mut stream, cancel).await;
        match result {
            Err(error) => stream.reply(&Reply::failed(error)).await,
            Ok(RawOutput {
                exit,
                stdout,
                stderr,
            }) => {
                let exit = Reply::Ended {
                    code: exit.exit_code,
                    number: exit.signal_number,
                    signal: exit.signal_name,
                    stdout: stdout.len(),
                    stderr: stderr.len(),
                };
                stream.reply(&exit).await?;
                stream.write_all(&stdout).await?;
                stream.write_all(&stderr).await
            }
        }
    }

    async fn serve_process(
        &self,
        git: &GitRunner,
        stream: &mut WslStream,
        cancel: CancellationToken,
    ) -> Result<RawOutput, PortError> {
        let guest_command = stream.read_reply().await?;
        let (send, mut receive) = mpsc::channel(1);
        let launch =
            StepLaunch::receive(stream, git, Arc::new(Approval(send)), cancel.clone()).await?;
        let start = self.start(launch, guest_command);
        tokio::pin!(start);
        let process = loop {
            tokio::select! {
                result=&mut start=>break result?,
                Some(Pending{line,shown,allowed})=receive.recv()=>{
                    stream.reply(&Reply::Check{line,shown}).await?;
                    stream.read_reply::<()>().await?;
                    allowed.send(()).map_err(|()|"The step stopped during approval.")?;
                }
                _=stream.read_u8()=>cancel.cancel(),
            }
            if cancel.is_cancelled() {
                // Complete an in-flight recorded spawn so it can be reaped.
                break start.await?;
            }
        };
        let process_id = process
            .process_id
            .expect("a server launches its process locally");
        let peak =
            tokio::task::spawn_blocking(move || read_process_peak_bytes(process_id)).await??;
        stream.reply(&Reply::Started(peak)).await?;
        let output = process.wait();
        tokio::pin!(output);
        tokio::select! {
            result=&mut output=>result,
            _=stream.read_u8()=>{
                cancel.cancel();
                output.await
            }
        }
    }
}

async fn receive_output(
    mut stream: WslStream,
    cancel: CancellationToken,
    redaction: Arc<RunRedaction>,
) -> Result<RawOutput, PortError> {
    let reply = tokio::select! {
        result=Reply::receive(&mut stream,&redaction)=>result?,
        ()=cancel.cancelled()=>{
            stream.shutdown().await?;
            Reply::receive(&mut stream,&redaction).await?
        }
    };
    let Reply::Ended {
        code,
        number,
        signal,
        stdout,
        stderr,
    } = reply
    else {
        return Err("Expected the process outcome.".into());
    };
    if stdout > super::STREAM_BYTES || stderr > super::STREAM_BYTES {
        return Err("The step exceeded its process output limit.".into());
    }
    let exit = ChildExit {
        exit_code: code,
        signal_number: number,
        signal_name: signal,
    };
    Ok(RawOutput {
        exit,
        stdout: read_bytes(&mut stream, stdout).await?,
        stderr: read_bytes(&mut stream, stderr).await?,
    })
}

struct Pending {
    line: String,
    shown: String,
    allowed: oneshot::Sender<()>,
}

struct Approval(mpsc::Sender<Pending>);

impl StepActionApproval for Approval {
    fn check_step_action(
        &self,
        check: StepActionCheck,
    ) -> BoxFuture<'_, Result<StepActionVerdict, PortError>> {
        Box::pin(async move {
            let StepAction::Command { line, shown_line } = check.action else {
                return Err("Expected a shell command.".into());
            };
            let (allowed, wait) = oneshot::channel();
            self.0
                .send(Pending {
                    line,
                    shown: shown_line,
                    allowed,
                })
                .await
                .map_err(|mpsc::error::SendError(_)| "The workflow command ended.")?;
            tokio::select! {
                ()=check.cancel.cancelled()=>Err("The step was canceled.".into()),
                result=wait=>{result?;Ok(StepActionVerdict::Allowed)}
            }
        })
    }
}
