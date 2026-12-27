//! Keep a bundled service and the app that owns it on the same release.
//! A check never starts the service. Only the app may stage its archive.

use std::io::Write;
use std::process::Stdio;
use std::time::Duration;

use anyhow::{Context as _, ensure};
use sidekicks_contracts::release_manifest::{
    APP_UPDATE_CHECK_ARGUMENT, APP_UPDATE_STAGE_ARGUMENT, AppUpdateReply,
};
use sidekicks_platforms::service_registration;
use tokio::io::{AsyncBufReadExt as _, AsyncReadExt as _, BufReader};
use tokio::process::Command;

use super::registration::refuse_other_home;
use crate::command_context::CommandContext;
use crate::connected_command::{interruptible, run_listening_for_ctrl_c};
use crate::exit_codes::ExitCode;

const MAX_REPLY_BYTES: u64 = 512;
const APP_TIMEOUT: Duration = Duration::from_secs(16 * 60);

/// Check or stage the installed app's update. Fail on an ambiguous owner,
/// an unavailable feed or an answer inconsistent with the requested action.
pub(super) fn update<Output: Write, ErrorOutput: Write>(
    check: bool,
    context: &mut CommandContext<Output, ErrorOutput>,
) -> anyhow::Result<ExitCode> {
    if let Some(registration) = service_registration() {
        refuse_other_home(registration)?;
        let command = {
            let _hold = registration.hold_registration(false)?;
            registration.app_update_command()?
        };
        if let Some(command) = command {
            let answer = run_listening_for_ctrl_c(async move |ctrl_c| {
                interruptible(ctrl_c, async move {
                    tokio::time::timeout(APP_TIMEOUT, ask_app(command, check))
                        .await
                        .context("The app did not answer the update request in time.")?
                })
                .await
            })?;
            return report_app_update(&mut context.stdout, check, answer);
        }
    }
    anyhow::bail!("This service has no bundled updater. Update it through its installer.")
}

// A normal launch during a long download can turn the answering instance
// into the running app. Wait for its one framed reply, never for app exit.
async fn ask_app(command: std::process::Command, check: bool) -> anyhow::Result<AppUpdateReply> {
    let mut child = Command::from(command)
        .arg(if check {
            APP_UPDATE_CHECK_ARGUMENT
        } else {
            APP_UPDATE_STAGE_ARGUMENT
        })
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .context("Could not ask the installed app to check for updates.")?;
    let output = child
        .stdout
        .take()
        .context("The app has no update reply stream.")?;
    let mut answer = Vec::new();
    BufReader::new(output)
        .take(MAX_REPLY_BYTES)
        .read_until(b'\n', &mut answer)
        .await?;
    ensure!(
        answer.ends_with(b"\n"),
        "The app did not answer the update request."
    );
    serde_json::from_slice(&answer).context("Could not read the app’s update reply.")
}

fn report_app_update(
    output: &mut impl Write,
    check: bool,
    answer: AppUpdateReply,
) -> anyhow::Result<ExitCode> {
    let code = match answer {
        AppUpdateReply::Current {} => {
            writeln!(output, "The app and the background service are up to date.")?;
            ExitCode::Success
        }
        AppUpdateReply::Available { version } | AppUpdateReply::Ready { version } if check => {
            writeln!(output, "Update {} is available.", version.as_str())?;
            ExitCode::UpdateAvailable
        }
        AppUpdateReply::Ready { version } => {
            writeln!(
                output,
                "Update {} is ready. Restart the app to finish.",
                version.as_str()
            )?;
            ExitCode::Success
        }
        AppUpdateReply::Available { .. } | AppUpdateReply::Failed {} => {
            anyhow::bail!(
                "Could not {} the app update. Check Settings in the app.",
                if check { "check for" } else { "download" }
            );
        }
    };
    output.flush()?;
    Ok(code)
}
