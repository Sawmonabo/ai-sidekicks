//! `sidekicks data restore <backup>`: with the background service stopped and the person's yes,
//! the daemon's own program puts back what the backup holds. The question names when the backup
//! was taken, read from its manifest; `--yes` skips both. The service is left stopped.

use std::ffi::OsString;
use std::io::Write;
use std::path::{self, Path, PathBuf};

use anyhow::Context as _;
use clap::Args;
use sidekicks_contracts::daemon::backup::{
    BACKUP_MISSING_DISTRIBUTION_MESSAGE, BackupManifest, DATABASE_RESTORE_MODE,
    DaemonBackupRestoredPayload, read_backup_manifest,
};
use sidekicks_platforms::wsl::GuestCli;
use sidekicks_std::file::manifest::manifest_reader;
use tokio_util::sync::CancellationToken;

use crate::command_context::CommandContext;
use crate::commands::data::offline_mode::run_offline_command;
use crate::confirmation::{ConfirmationArgs, confirm};
use crate::connected_command::run_on_host;
use crate::exit_codes::{CommandFailure, ExitCode};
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
/// answers success, with the done line on stdout when the restore ran. Fails with
/// [`CommandFailure::BackupUnreadable`] when the question cannot name the backup, and as
/// [`run_offline_command`] does: refused while the service runs, the confirmation unanswerable,
/// the restore refused (with `--yes`, a folder holding no backup as `daemon.backup.notFound`) or
/// failed, or a write to the output failing.
pub(crate) fn restore_data<Output: Write, ErrorOutput: Write>(
    args: &RestoreArgs,
    context: &mut CommandContext<Output, ErrorOutput>,
) -> anyhow::Result<ExitCode> {
    let backup = path::absolute(&args.backup)
        .with_context(|| format!("could not resolve {}", args.backup.display()))?;
    let mut mode_arguments = DATABASE_RESTORE_MODE.map(OsString::from).to_vec();
    mode_arguments.push(backup.clone().into_os_string());
    let prompt = &mut context.stderr;
    let outcome = run_offline_command::<DaemonBackupRestoredPayload>(
        &context.instance,
        "restore",
        async |cancel: &CancellationToken| {
            if args.confirmation.yes {
                return Ok(true);
            }
            let manifest = read_manifest(&backup)?;
            let question = format!(
                "Restore the backup from {}? What this app keeps now is replaced by the backup's \
                 copy.",
                LocalClock::read()?.date_and_time(&manifest.taken_at)
            );
            confirm(&question, &args.confirmation, prompt, cancel).await
        },
        mode_arguments,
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

/// The manifest in the folder `backup`, read and checked. Fails with
/// [`CommandFailure::BackupUnreadable`] when it is missing, does not read, does not parse or
/// breaks a manifest's rules.
fn read_manifest(backup: &Path) -> anyhow::Result<BackupManifest> {
    let unreadable = |source| CommandFailure::BackupUnreadable {
        backup: backup.to_path_buf(),
        source,
    };
    read_backup_manifest(backup, manifest_reader(None))
        .map_err(|failure| unreadable(Some(failure)))?
        .ok_or_else(|| unreadable(None).into())
}
