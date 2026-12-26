//! The hosted account belongs to this computer's background service.

use std::io::Write;

use anyhow::Context as _;
use clap::Subcommand;
use futures::StreamExt as _;
use sidekicks_client::daemon_connection::HANDSHAKE_DEADLINE;
use sidekicks_client::error::ClientError;
use sidekicks_client::transport::subscription::Subscription;
use sidekicks_contracts::account::sign_in::{AccountSignInState, AccountSignOut};
use sidekicks_contracts::method_descriptor::EmptyPayload;
use sidekicks_platforms::wsl::GuestCli;

use self::login::login;
use self::show::show;
use crate::command_context::CommandContext;
use crate::commands::daemon::start::{DaemonStart, RepairLine, start_daemon};
use crate::connected_command::{MissingGateway, run_connected};
use crate::exit_codes::ExitCode;

mod login;
mod show;

pub(crate) use show::describe_sign_out;

/// The hosted account commands.
#[derive(Debug, Subcommand)]
pub(crate) enum AccountCommand {
    /// Sign this computer in. Enter the relay address when asked on the first sign-in.
    Login {
        /// Print the address and take a pasted code without opening a browser.
        #[arg(long)]
        no_browser: bool,
    },
    /// Sign this computer out of the hosted account.
    Logout,
    /// Show the hosted account's name and id or the current sign-in state.
    Show,
}

/// Starts a stopped service for sign-in and sign-out only. Fails on service or terminal errors.
pub(crate) fn run_account_command<Output: Write, ErrorOutput: Write>(
    command: &AccountCommand,
    guest: Option<GuestCli>,
    context: &mut CommandContext<Output, ErrorOutput>,
) -> anyhow::Result<ExitCode> {
    let stderr = &mut context.stderr;
    let missing = match command {
        AccountCommand::Login { no_browser } => MissingGateway::Login {
            no_browser: *no_browser,
        },
        AccountCommand::Logout => MissingGateway::Logout,
        AccountCommand::Show => MissingGateway::Start,
    };
    if guest.is_none() && !matches!(command, AccountCommand::Show) {
        let mut repair = RepairLine::new(stderr);
        let started = start_daemon(&context.instance, None, HANDSHAKE_DEADLINE, |details| {
            repair.show(details);
        });
        repair.finish()?;
        if let DaemonStart::Started {
            scope_refused: Some(error),
        } = started?
        {
            writeln!(
                stderr,
                "The background service stops when you log out: {error}"
            )?;
        }
    }
    let result = run_connected(
        &context.instance,
        guest,
        missing,
        async |connection, cancel| {
            let client = connection.client();
            match command {
                AccountCommand::Login { no_browser } => {
                    login(client, *no_browser, stderr, cancel).await
                }
                AccountCommand::Logout => {
                    client
                        .call_until::<AccountSignOut>(&EmptyPayload {}, cancel)
                        .await?;
                    Ok(Some("Signed out".to_owned()))
                }
                AccountCommand::Show => tokio::select! {
                    result = show(client) => result.map(Some),
                    () = cancel.cancelled() => Err(ClientError::Canceled.into()),
                },
            }
        },
    )?;
    let Some(line) = result else {
        // A cancellation in another window has no diagnostic and is not a local Ctrl-C.
        return Ok(ExitCode::TemporaryFailure);
    };
    writeln!(context.stdout, "{line}")?;
    context.stdout.flush()?;
    Ok(ExitCode::Success)
}

async fn next_state(
    states: &mut Subscription<AccountSignInState>,
) -> anyhow::Result<AccountSignInState> {
    Ok(states
        .next()
        .await
        .context("the background service stopped reporting sign-in")??)
}
