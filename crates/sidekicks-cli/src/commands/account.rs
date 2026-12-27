//! The hosted account belongs to this computer's background service.

use std::io::Write;

use anyhow::Context as _;
use clap::Subcommand;
use futures::StreamExt as _;
use garde::Validate as _;
use sidekicks_client::daemon_connection::HANDSHAKE_DEADLINE;
use sidekicks_client::transport::subscription::Subscription;
use sidekicks_contracts::account::methods::{AccountNameUpdate, AccountNameUpdateRequest};
use sidekicks_contracts::account::sign_in::{
    AccountDelete, AccountDeleteRequest, AccountSignInState, AccountSignOut,
};
use sidekicks_contracts::method_descriptor::EmptyPayload;
use sidekicks_contracts::wire::text::FreeFormText;
use sidekicks_platforms::wsl::GuestCli;

use self::login::login;
use self::show::{current_state, show};
use super::{CommandClient, one_line};
use crate::command_context::CommandContext;
use crate::commands::daemon::start::{DaemonStart, RepairLine, start_daemon};
use crate::confirmation::{ConfirmationArgs, confirm};
use crate::connected_command::{MissingGateway, run_connected};
use crate::exit_codes::{CommandFailure, ExitCode};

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
    Show {
        /// Require a signed-in account and print the hosted id and name as JSON.
        #[arg(long)]
        json: bool,
    },
    /// Change your hosted account name without changing past activity.
    Rename {
        /// The new display name. Quote a name that contains spaces.
        #[arg(value_parser = name_update)]
        name: AccountNameUpdateRequest,
        /// Print the service receipt as JSON.
        #[arg(long)]
        json: bool,
    },
    /// Permanently delete the hosted account and sign out. Local data stays.
    Delete {
        #[command(flatten)]
        confirmation: ConfirmationArgs,
        /// Write the service result as JSON.
        #[arg(long)]
        json: bool,
    },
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
        AccountCommand::Show { .. }
        | AccountCommand::Rename { .. }
        | AccountCommand::Delete { .. } => MissingGateway::Start,
    };
    if guest.is_none()
        && matches!(
            command,
            AccountCommand::Login { .. } | AccountCommand::Logout
        )
    {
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
                AccountCommand::Rename { name, json } => {
                    let client = CommandClient {
                        guest,
                        client,
                        cancel,
                        json: *json,
                    };
                    let receipt = client.call::<AccountNameUpdate>(name).await?;
                    client
                        .render(&receipt, |_| {
                            Ok(format!(
                                "Hosted account renamed · {}",
                                one_line(name.display_name.as_str())
                            ))
                        })
                        .map(Some)
                }
                AccountCommand::Show { json } | AccountCommand::Delete { json, .. } => {
                    let client = CommandClient {
                        guest,
                        client,
                        cancel,
                        json: *json,
                    };
                    let AccountCommand::Delete { confirmation, .. } = command else {
                        return show(&client).await.map(Some);
                    };
                    let state = current_state(&client).await?;
                    delete(&client, state, confirmation, stderr).await
                }
            }
        },
    )?;
    let Some(line) = result else {
        // A declined deletion is a no-op. A login canceled elsewhere did not sign in.
        return Ok(if matches!(command, AccountCommand::Delete { .. }) {
            ExitCode::Success
        } else {
            ExitCode::TemporaryFailure
        });
    };
    writeln!(context.stdout, "{line}")?;
    context.stdout.flush()?;
    Ok(ExitCode::Success)
}

fn name_update(text: &str) -> Result<AccountNameUpdateRequest, String> {
    let request = AccountNameUpdateRequest {
        display_name: FreeFormText::new(text.to_owned()).map_err(|error| error.to_string())?,
    };
    request
        .validate()
        .map_err(|error| format!("Choose a shorter name · {error}"))?;
    Ok(request)
}

async fn delete(
    client: &CommandClient<'_>,
    state: AccountSignInState,
    confirmation: &ConfirmationArgs,
    prompt: &mut impl Write,
) -> anyhow::Result<Option<String>> {
    let AccountSignInState::SignedIn {
        user_id,
        display_name,
        relay_origin: Some(origin),
    } = state
    else {
        return Err(CommandFailure::HostedAccountRequired.into());
    };
    let question = format!(
        "Permanently delete the hosted account {} ({user_id}) on {} and sign out? \
         Local data stays on this computer.",
        one_line(display_name.as_str()),
        one_line(origin.as_str()),
    );
    if !confirm(&question, confirmation, prompt, client.cancel).await? {
        return Ok(None);
    }
    let request = AccountDeleteRequest {
        expected_user_id: user_id,
        expected_relay_origin: origin,
    };
    let result = client.call::<AccountDelete>(&request).await?;
    client
        .render(
            &result,
            |_| Ok("Hosted account deleted · Signed out".into()),
        )
        .map(Some)
}

async fn next_state(
    states: &mut Subscription<AccountSignInState>,
) -> anyhow::Result<AccountSignInState> {
    Ok(states
        .next()
        .await
        .context("the background service stopped reporting sign-in")??)
}
