//! `sidekicks data export <folder>`: the background service exports everything it keeps into a new
//! folder, its progress on stderr one line each time it changes, and the folder it wrote on stdout
//! once it is done. A Ctrl-C stops the export, and the command ends as the Ctrl-C does.

use std::io::Write;
use std::path::PathBuf;

use anyhow::anyhow;
use clap::Args;
use futures::StreamExt as _;
use sidekicks_client::error::ClientError;
use sidekicks_client::transport::json_rpc::JsonRpcClient;
use sidekicks_contracts::daemon::data::{
    DaemonDataExportCancel, DaemonDataExportCancelRequest, DaemonDataExportStart,
    DaemonDataExportStartRequest, DaemonDataExportSubscribe, DaemonDataExportSubscribeRequest,
    DataExportJobId, DataExportProgress,
};
use sidekicks_platforms::wsl::GuestCli;
use sidekicks_std::number::LocalNumberFormat;

use crate::command_context::CommandContext;
use crate::commands::{one_line, service_path};
use crate::connected_command::{MissingGateway, run_connected};
use crate::exit_codes::ExitCode;

/// The `data export` command's argument.
#[derive(Debug, Args)]
pub(crate) struct ExportArgs {
    /// The new folder to export into; it must not exist yet.
    folder: PathBuf,
}

/// Exports into the folder, resolved against the working folder, and answers success once the
/// service finished it. Fails as the path cannot be sent, as the service refuses or fails the
/// export, as a write to the output fails, and as a canceled call after a Ctrl-C.
pub(crate) fn export_data<Output: Write, ErrorOutput: Write>(
    args: &ExportArgs,
    guest: Option<GuestCli>,
    context: &mut CommandContext<Output, ErrorOutput>,
) -> anyhow::Result<ExitCode> {
    let stderr = &mut context.stderr;
    let numbers = LocalNumberFormat::read();
    let exported = run_connected(
        &context.instance,
        guest,
        MissingGateway::Start,
        async |connection, cancel| {
            let destination = service_path(&args.folder, guest, cancel).await?;
            let client = connection.client();
            // Not canceled by the token: an export the service started is canceled by its id below.
            let job_id = client
                .call::<DaemonDataExportStart>(&DaemonDataExportStartRequest { destination })
                .await?
                .job_id;
            let request = DaemonDataExportSubscribeRequest { job_id };
            let (_, mut progress) = tokio::select! {
                opened = client.subscribe::<DaemonDataExportSubscribe>(&request) => opened?,
                () = cancel.cancelled() => return cancel_export(client, job_id).await,
            };
            loop {
                let emission = tokio::select! {
                    emission = progress.next() => emission,
                    () = cancel.cancelled() => return cancel_export(client, job_id).await,
                };
                let update = emission.ok_or_else(|| {
                    anyhow!(
                        "the background service stopped telling the export's progress \
                         before it ended"
                    )
                })??;
                match update {
                    DataExportProgress::Running {
                        sessions_exported,
                        sessions_total,
                    } => {
                        let line = format!(
                            "Exporting… {} of {}.\n",
                            numbers.count(sessions_exported.get()),
                            describe_session_count(sessions_total.get(), &numbers)
                        );
                        stderr.write_all(line.as_bytes())?;
                        stderr.flush()?;
                    }
                    DataExportProgress::Completed {
                        path,
                        sessions_exported,
                        ..
                    } => {
                        return Ok(format!(
                            "Exported {} to {}.\n",
                            describe_session_count(sessions_exported.get(), &numbers),
                            one_line(path.as_str())
                        ));
                    }
                    DataExportProgress::Failed { message } => {
                        return Err(anyhow!("the export failed: {}", one_line(message.as_str())));
                    }
                    DataExportProgress::Canceled { path } => {
                        return Err(anyhow!(
                            "the export was canceled; {} holds what was written before it stopped",
                            one_line(path.as_str())
                        ));
                    }
                }
            }
        },
    )?;
    context.stdout.write_all(exported.as_bytes())?;
    context.stdout.flush()?;
    Ok(ExitCode::Success)
}

/// Asks the service to stop `job_id` after the person's Ctrl-C, then fails as the canceled call
/// the Ctrl-C ending is read from; fails as the cancel does when the service refuses it.
async fn cancel_export<T>(client: &JsonRpcClient, job_id: DataExportJobId) -> anyhow::Result<T> {
    // `call`, not `call_until`: the token is already canceled, which would send nothing.
    client
        .call::<DaemonDataExportCancel>(&DaemonDataExportCancelRequest { job_id })
        .await?;
    Err(ClientError::Canceled.into())
}

// `count` sessions, the number as the person's locale writes it.
fn describe_session_count(count: u64, numbers: &LocalNumberFormat) -> String {
    if count == 1 {
        "1 session".to_owned()
    } else {
        format!("{} sessions", numbers.count(count))
    }
}
