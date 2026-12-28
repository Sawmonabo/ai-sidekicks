//! Claude Code commands that run once and exit: started as every child of the daemon starts, in
//! their resolved build's environment alone, every exporter and every hook of the person's off,
//! kept on their account where they run on an account's home, with their exit read and, where
//! asked, their output handed to the caller as it arrives and the tail of their error output.

use std::future::pending;
use std::io;
use std::path::Path;
use std::process::Stdio;
use std::time::Duration;

use sidekicks_contracts::error::ERROR_MESSAGE_MAX_LEN;
use sidekicks_platforms::{
    ChildExit, PathRules, Spawner, is_native_spawn_refusal, read_child_exit, wrap_child_command,
};
use sidekicks_provider::account::read_folder::ReadFolderSelection;
use sidekicks_provider::driver::ProviderAccountFolders;
use sidekicks_provider::driver::contract::account::ProviderSignOutProgress;
use sidekicks_provider::spawned_version::ResolvedProviderExecutable;
use sidekicks_provider::wsl::{self, GuestLaunchCheck};
use sidekicks_std::output_tail::{OutputTail, read_output_chunks};
use tokio::io::AsyncWriteExt as _;
use tokio_util::sync::CancellationToken;

use super::arguments::CLAUDE_SETTINGS_FLAG;
use super::command::compose_claude_command;
use super::settings::ClaudeSpawnSettings;
use super::settings::account_pins::read_account_telemetry;
use crate::account::ClaudeProbeFolders;
use crate::mcp::config::publication::CommandTarget;
use crate::session::settings_file::ClaudeSettingsReadError;

/// The longest one write of Claude Code's MCP config runs: the wait for Claude Code's lock and
/// every `claude` command the write runs share one deadline this far from the write's start.
pub(crate) const CLAUDE_MCP_WRITE_TIMEOUT: Duration = Duration::from_secs(30);

/// What a one-shot command's caller hands each chunk of the command's output to, as it arrives,
/// free to borrow the caller's own values for `'output`.
pub(crate) type ClaudeOneShotOutputTaker<'output> = dyn FnMut(&[u8]) + Send + 'output;

/// Which scoped MCP command runs against the checked profile.
pub(crate) enum ClaudeMcpAction<'a> {
    /// Send the private declaration on stdin after verification.
    Add(&'a [u8]),
    /// Read back the declaration without retaining any provider output.
    Get,
    /// Remove the observed entry and retain a complete refusal for redaction.
    Remove,
}

/// Standard input and error capture for a command. Plugin answers discard diagnostics.
/// An MCP addition can report only a complete refusal about the public server name.
pub(crate) enum ClaudeCommandInput<'a> {
    /// Close stdin and discard errors.
    Closed,
    /// Read the same isolated login that just completed. Keep no error output.
    LoginStatus(ClaudeProbeFolders),
    /// Close stdin, discard errors and authorize logout only at dispatch.
    SignOut {
        /// The original configuration and sign-in store.
        folders: &'a ProviderAccountFolders,
        /// Remains available to the caller after a timeout.
        progress: &'a mut ProviderSignOutProgress,
        /// The distribution's isolated configuration, held from creation.
        temporary: Option<ReadFolderSelection>,
    },
    /// Close stdin and keep the tail of stderr.
    KeepErrors,
    /// Write secret answers on stdin and discard stderr.
    Secrets(&'a [u8]),
    /// Guard an MCP command and its executable. Only an add receives a declaration.
    Mcp {
        /// The command determines what may be sent and what errors to retain.
        action: ClaudeMcpAction<'a>,
        /// The selected profile and expected server entry to recheck before dispatch.
        target: CommandTarget<'a>,
    },
}

/// How a one-shot command ended.
pub(crate) struct ClaudeOneShotExit {
    /// Its exit code, or the signal that ended it.
    pub(crate) exit: ChildExit,
    /// The tail of what it wrote to its error output, where the caller kept it.
    pub(crate) error_output: Option<String>,
}

/// Why a one-shot command's exit was not read.
#[derive(Debug, thiserror::Error)]
pub(crate) enum ClaudeOneShotError {
    /// The command could not start.
    #[error("the Claude Code command could not start")]
    Start(#[source] io::Error),
    /// The wait for its exit failed.
    #[error("the Claude Code command's exit could not be waited for")]
    Wait(#[source] io::Error),
    /// The person's settings copy in the account's home it runs on could not be read.
    #[error("the person's Claude Code settings copy in an account's home could not be read")]
    SettingsCopy(#[source] ClaudeSettingsReadError),
}

/// The command line of a Claude Code subcommand run outside the launcher: `settings` inline, then
/// `subcommand`. The document goes first, since the root parser takes its own options only before
/// a subcommand, and Claude Code reads it before any command runs.
pub(crate) fn compose_claude_subcommand_arguments(
    settings: &ClaudeSpawnSettings,
    subcommand: &[&str],
) -> Vec<String> {
    let document =
        serde_json::to_string(settings).expect("the settings document always serializes");
    [CLAUDE_SETTINGS_FLAG.to_owned(), document]
        .into_iter()
        .chain(subcommand.iter().map(|argument| (*argument).to_owned()))
        .collect()
}

/// Disable exporters and pin a subcommand to the selected account. A temporary
/// sign-in home has no settings copy, so it supplies an empty list.
pub(crate) fn compose_claude_subcommand_settings(
    executable: &ResolvedProviderExecutable,
    telemetry: Option<Vec<String>>,
) -> ClaudeSpawnSettings {
    let mut settings = ClaudeSpawnSettings::export_off();
    if let Some(names) = telemetry {
        let rules = executable
            .guest
            .as_ref()
            .map_or(PathRules::NATIVE, |_| PathRules::Posix);
        settings.pin_to_account(&executable.environment, names, rules);
    }
    settings
}

/// Runs `executable` with `arguments` after the export-off settings, pinned to its account where it
/// runs on `account_home`, in `working_folder`, in the build's environment alone, started on
/// `spawner`'s thread as every child of the daemon starts, and reads its exit. Its output is read
/// to its end, each chunk of its bytes handed to `take_output` as it arrives, where the caller
/// gives one. The input policy selects whether to retain the error tail.
/// A caller bounds the run by
/// dropping it, which kills the command. Fails as the settings copy cannot be read, the command
/// cannot start or the wait for its exit fails.
pub(crate) async fn run_claude_one_shot(
    spawner: &Spawner,
    executable: &ResolvedProviderExecutable,
    arguments: &[&str],
    account_home: Option<&Path>,
    working_folder: &Path,
    take_output: Option<&mut ClaudeOneShotOutputTaker<'_>>,
    input: ClaudeCommandInput<'_>,
) -> Result<ClaudeOneShotExit, ClaudeOneShotError> {
    let telemetry = match (&executable.guest, account_home) {
        (_, None) => None,
        (None, Some(home)) => Some(
            read_account_telemetry(home)
                .await
                .map_err(ClaudeOneShotError::SettingsCopy)?,
        ),
        (Some(_), Some(_))
            if matches!(
                input,
                ClaudeCommandInput::LoginStatus(_)
                    | ClaudeCommandInput::SignOut {
                        temporary: Some(_),
                        ..
                    }
            ) =>
        {
            Some(Vec::new())
        }
        (Some(guest), Some(_)) => {
            let names = super::own_setup::distribution::hand_over(
                spawner,
                guest,
                &executable.environment,
                None,
            )
            .await
            .map_err(|error| ClaudeOneShotError::Start(io::Error::other(error)))?
            .ok_or_else(|| ClaudeOneShotError::Start(io::ErrorKind::InvalidInput.into()))?;
            Some(names)
        }
    };
    let settings = compose_claude_subcommand_settings(executable, telemetry);
    let keeps_errors = matches!(
        input,
        ClaudeCommandInput::KeepErrors
            | ClaudeCommandInput::Mcp {
                action: ClaudeMcpAction::Add(_) | ClaudeMcpAction::Remove,
                ..
            }
    );
    let mut sign_out = None;
    let mut login = None;
    let mut mcp = None;
    let mut removing = false;
    let bytes = match input {
        ClaudeCommandInput::Closed | ClaudeCommandInput::KeepErrors => None,
        ClaudeCommandInput::LoginStatus(selection) => {
            login = Some(selection);
            None
        }
        ClaudeCommandInput::SignOut {
            folders,
            progress,
            temporary,
        } => {
            sign_out = Some((folders, progress, temporary));
            None
        }
        ClaudeCommandInput::Secrets(bytes) => Some(bytes),
        ClaudeCommandInput::Mcp { action, target } => {
            mcp = Some(target);
            match action {
                ClaudeMcpAction::Add(bytes) => Some(bytes),
                ClaudeMcpAction::Get => None,
                ClaudeMcpAction::Remove => {
                    removing = true;
                    None
                }
            }
        }
    };
    // A wrapper failure or lost acknowledgement can follow a successful removal.
    let launch_error = |error, removal_sent| {
        if removal_sent {
            ClaudeOneShotError::Wait(error)
        } else {
            ClaudeOneShotError::Start(error)
        }
    };
    let arguments = compose_claude_subcommand_arguments(&settings, arguments);
    if let Some(guest) = &executable.guest {
        let command = wsl::GuestCommand::provider(
            &executable.start,
            arguments,
            executable.environment.clone(),
            working_folder.to_owned(),
            Vec::new(),
        );
        let mut record;
        let mut guest_input = wsl::GuestLaunchInput::NoSecret;
        let mut removal_sent = false;
        let mut removal_progress = |dispatch| {
            removal_sent = matches!(dispatch, wsl::GuestDispatch::Sent);
        };
        let check = if let Some((folders, progress, temporary)) = &mut sign_out {
            let temporary = temporary
                .as_ref()
                .filter(|folder| folder.path() == working_folder)
                .ok_or_else(|| ClaudeOneShotError::Start(io::ErrorKind::InvalidInput.into()))?;
            record = move |dispatch| progress.guest_dispatch(dispatch);
            GuestLaunchCheck {
                account: Some((&crate::DESCRIPTOR, *folders)),
                temporary: Some(temporary),
                progress: Some(&mut record),
            }
        } else if removing {
            guest_input = wsl::GuestLaunchInput::GrantAtDequeue;
            GuestLaunchCheck {
                progress: Some(&mut removal_progress),
                ..GuestLaunchCheck::default()
            }
        } else {
            login
                .as_ref()
                .map_or_default(ClaudeProbeFolders::guest_check)
        };
        // Only a guest MCP command needs a second configuration read at dispatch.
        // Keep that future out of every other command's launch state.
        let verification = mcp.as_ref().map(|target| Box::pin(target.verify()));
        let child = wsl::launch_checked(
            spawner,
            guest,
            command,
            guest_input,
            check,
            async move {
                if let Some(verification) = verification {
                    verification.await?;
                }
                Ok(())
            },
            pending(),
        )
        .await
        .map_err(|error| launch_error(error, removal_sent))?;
        let _ends = child.ends;
        return finish_command(
            Some(child.input),
            Some(child.output),
            keeps_errors.then_some(child.error),
            take_output,
            bytes,
            mcp,
            async move { child.exit.await.map_err(io::Error::other)? },
        )
        .await;
    }
    let mut command = compose_claude_command(
        &executable.start,
        &arguments,
        &executable.environment,
        working_folder,
    );
    command
        .stdin(if bytes.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(if take_output.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stderr(if keeps_errors {
            Stdio::piped()
        } else {
            Stdio::null()
        });
    let daemon_pid = std::process::id();
    let (pending, dispatch) = if let Some((folders, progress, _)) = sign_out.as_mut() {
        let (receipt, sender) = progress.native_dispatch();
        (Some(receipt), Some(((*folders).clone(), sender)))
    } else {
        (None, None)
    };
    let (_guard, check) = login
        .map(|folders| folders.native_check(CancellationToken::new()))
        .unzip();
    let (_mcp_guard, verify_entry, mcp_check) = if let Some(target) = &mcp {
        let (guard, verify, check) = target
            .native_check(executable)
            .await
            .map_err(ClaudeOneShotError::Start)?;
        (Some(guard), Some(verify), Some(check))
    } else {
        (None, None, None)
    };
    let (spawned, refused) = spawner
        .run_checked(verify_entry, move || {
            let mut refused = false;
            let mut removal_sent = false;
            let child = wrap_child_command(command, daemon_pid).spawn_with(|native| {
                if let Some(check) = check {
                    check()?;
                }
                if let Some(check) = mcp_check {
                    check()?;
                }
                if let Some((folders, sender)) = dispatch {
                    folders.verify_entry()?;
                    sender.send(()).map_err(|()| io::ErrorKind::Interrupted)?;
                }
                removal_sent = removing;
                native.spawn().inspect_err(|error| {
                    refused = is_native_spawn_refusal(error);
                })
            });
            let child = child.map_err(|error| launch_error(error, removal_sent && !refused));
            (child, refused)
        })
        .await
        .map_err(ClaudeOneShotError::Start)?;
    drop(pending);
    if refused && let Some((_, progress, _)) = &mut sign_out {
        progress.refused();
    }
    let mut child = spawned?;
    finish_command(
        child.stdin().take(),
        child.stdout().take(),
        child.stderr().take(),
        take_output,
        bytes,
        mcp,
        async move {
            child
                .wait()
                .await
                .map(|status| read_child_exit(&status, None))
        },
    )
    .await
}

async fn finish_command(
    stdin: Option<impl tokio::io::AsyncWrite + Unpin>,
    output: Option<impl tokio::io::AsyncRead + Unpin>,
    error_output: Option<impl tokio::io::AsyncRead + Unpin>,
    take_output: Option<&mut ClaudeOneShotOutputTaker<'_>>,
    bytes: Option<&[u8]>,
    mcp: Option<CommandTarget<'_>>,
    wait: impl Future<Output = io::Result<ChildExit>>,
) -> Result<ClaudeOneShotExit, ClaudeOneShotError> {
    let requires_complete_error = mcp.is_some();
    let send_input = async move {
        if let (Some(mut stdin), Some(bytes)) = (stdin, bytes) {
            if let Some(target) = mcp {
                // Guest admission and both spawner queues may have waited after selection.
                target.verify().await?;
            }
            stdin.write_all(bytes).await?;
        }
        Ok::<(), io::Error>(())
    };
    // Both outputs are read beside the wait, so a command that fills its pipe still exits.
    let read_output = async {
        if let Some(output) = output {
            let mut take_output = take_output;
            read_output_chunks(output, "a Claude Code command's output", |chunk| {
                if let Some(take) = &mut take_output {
                    take(chunk);
                }
            })
            .await;
        }
    };
    let read_error_output = async {
        let error_output = error_output?;
        let mut tail = OutputTail::<ERROR_MESSAGE_MAX_LEN>::new();
        let mut received = 0_usize;
        read_output_chunks(
            error_output,
            "a Claude Code command's error output",
            |chunk| {
                received = received.saturating_add(chunk.len());
                tail.push(chunk);
            },
        )
        .await;
        // A tail alone could start inside a quoted configuration value.
        if requires_complete_error && received > ERROR_MESSAGE_MAX_LEN {
            return None;
        }
        Some(tail.into_text())
    };
    let (status, sent, (), error_output) =
        tokio::join!(wait, send_input, read_output, read_error_output);
    let status = status.map_err(ClaudeOneShotError::Wait)?;
    // A name refusal can close stdin before reading a large declaration.
    if let Err(error) = sent
        && (status.exit_code == 0 || error.kind() != io::ErrorKind::BrokenPipe)
    {
        return Err(ClaudeOneShotError::Wait(error));
    }
    Ok(ClaudeOneShotExit {
        exit: status,
        error_output,
    })
}

/// Runs `executable` with the given input policy. Returns its exit and output bytes, dropping
/// the whole reply if it exceeds `max_bytes`. Fails as [`run_claude_one_shot`] does.
pub(crate) async fn run_claude_one_shot_reply(
    spawner: &Spawner,
    executable: &ResolvedProviderExecutable,
    arguments: &[&str],
    account_home: Option<&Path>,
    working_folder: &Path,
    max_bytes: usize,
    input: ClaudeCommandInput<'_>,
) -> Result<(ClaudeOneShotExit, Option<Vec<u8>>), ClaudeOneShotError> {
    let mut reply: Option<Vec<u8>> = Some(Vec::new());
    let mut take_reply = |chunk: &[u8]| {
        let is_past_bound = reply
            .as_ref()
            .is_some_and(|bytes| bytes.len() + chunk.len() > max_bytes);
        if is_past_bound {
            reply = None;
        }
        if let Some(bytes) = &mut reply {
            bytes.extend_from_slice(chunk);
        }
    };
    let ended = run_claude_one_shot(
        spawner,
        executable,
        arguments,
        account_home,
        working_folder,
        Some(&mut take_reply),
        input,
    )
    .await?;
    Ok((ended, reply))
}

impl ClaudeOneShotExit {
    /// Whether it exited with code 0, which an end by a signal never is.
    pub(crate) fn is_success(&self) -> bool {
        self.exit.signal_number.is_none() && self.exit.exit_code == 0
    }
}
