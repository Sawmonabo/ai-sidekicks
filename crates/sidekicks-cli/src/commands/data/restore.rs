//! `sidekicks data restore <backup>`: with the background service stopped and the person's yes,
//! the daemon's own program puts back what the backup holds. The question names when the backup
//! was taken, read from its manifest; `--yes` skips both. The service is left stopped.

use std::ffi::OsString;
use std::io::Write;
use std::path::{self, Path, PathBuf};

use anyhow::Context as _;
use clap::Args;
use sidekicks_contracts::daemon::backup::{
    BACKUP_MISSING_DISTRIBUTION_MESSAGE, BackupListEntry, DATABASE_RESTORE_MODE,
    DaemonBackupRestoredPayload, RESTORE_APPLY, RESTORE_RECEIPT, RESTORE_SELECT,
};
use sidekicks_contracts::wire::id::mint_uuid_v7;
use sidekicks_platforms::wsl::GuestCli;
use tokio_util::sync::CancellationToken;

use crate::command_context::CommandContext;
use crate::commands::data::offline_mode::{run_offline_command, run_offline_mode};
use crate::confirmation::{ConfirmationArgs, confirm};
use crate::connected_command::run_on_host;
use crate::exit_codes::ExitCode;
use crate::local::LocalClock;

/// The `data restore` command's argument and option.
#[derive(Debug, Args)]
pub(crate) struct RestoreArgs {
    /// The backup's folder, which holds its manifest and its copy of the data.
    backup: PathBuf,
    #[command(flatten)]
    confirmation: ConfirmationArgs,
}

impl RestoreArgs {
    /// Hand the translated backup to Windows as a positional argument. Only failure returns.
    pub(crate) fn run_on_host(&self, guest: GuestCli) -> anyhow::Result<ExitCode> {
        run_on_host(guest, async {
            let mut arguments = vec![OsString::from("data"), OsString::from("restore")];
            if self.confirmation.yes {
                arguments.push("--yes".into());
            }
            arguments.push("--".into());
            arguments.push(guest.service_path(&self.backup).await?.into_os_string());
            Ok(arguments)
        })
    }
}

/// Restores the backup, resolved against the working folder, once the person confirms, and
/// read its exact receipt if the reply is lost. Propagate selection and restore failures.
pub(crate) fn restore_data<Output: Write, ErrorOutput: Write>(
    args: &RestoreArgs,
    context: &mut CommandContext<Output, ErrorOutput>,
) -> anyhow::Result<ExitCode> {
    let backup = path::absolute(&args.backup)
        .with_context(|| format!("could not resolve {}", args.backup.display()))?;
    let instance = &context.instance;
    let request_id = mint_uuid_v7().to_string();
    let mode = |operation: &str| {
        let mut arguments = DATABASE_RESTORE_MODE.map(OsString::from).to_vec();
        arguments.push(OsString::from(operation));
        arguments
    };
    let mut receipt = mode(RESTORE_RECEIPT);
    receipt.push(request_id.clone().into());
    let prompt = &mut context.stderr;
    let outcome = run_offline_command::<DaemonBackupRestoredPayload>(
        instance,
        "restore",
        async |program: &Path, cancel: &CancellationToken| {
            let mut apply = mode(RESTORE_APPLY);
            apply.push(request_id.into());
            apply.push(backup.clone().into_os_string());
            if !args.confirmation.yes {
                let mut inspect = mode(RESTORE_SELECT);
                inspect.push(backup.into_os_string());
                let entry: BackupListEntry = tokio::select! {
                    biased;
                    () = cancel.cancelled() => return Ok(None),
                    read = run_offline_mode(instance, program, inspect) => read?,
                };
                let question = format!(
                    "Restore the backup from {}? What this app keeps now is replaced by the \
                     backup's copy.",
                    LocalClock::read()?.date_and_time(&entry.taken_at)
                );
                if !confirm(&question, &args.confirmation, prompt, cancel).await? {
                    return Ok(None);
                }
                apply.push(entry.source.as_str().into());
            }
            Ok(Some(apply))
        },
        Some(receipt),
    )?;
    if let Some(restored) = outcome {
        if let Some(parts) = restored.kept_distribution_parts {
            for part in parts.as_slice() {
                let count = part.session_count.get();
                let noun = if count == 1 { "session" } else { "sessions" };
                let message = BACKUP_MISSING_DISTRIBUTION_MESSAGE
                    .replace("{sessions}", &format!("{count} {noun}"))
                    .replace("{distro}", part.distro.as_str());
                writeln!(context.stdout, "{message}")?;
            }
        } else {
            write!(context.stdout, "Restored the backup. ")?;
        }
        writeln!(
            context.stdout,
            "Start the background service with sidekicks daemon start."
        )?;
        context.stdout.flush()?;
    }
    Ok(ExitCode::Success)
}
