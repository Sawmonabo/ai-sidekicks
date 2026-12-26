//! The local service owns provider registrations, credentials, sign-in and usage.
//! Hosted identity is separate and has its own commands.

use std::io::Write;

use clap::{ArgGroup, Args, Subcommand, ValueEnum};
use serde::de::DeserializeOwned;
use serde::de::value::{Error, StrDeserializer};
use sidekicks_client::error::ClientError;
use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::machine::settings::{
    MachineSettingsChange, MachineSettingsUpdate, MachineSettingsUpdateRequest,
};
use sidekicks_contracts::provider::account::methods::{
    ProviderAccountInUseDetails, ProviderAccountRemedyDetails, ProviderAccountUsageGrouping,
};
use sidekicks_contracts::provider::account::record::readiness::ProviderCredentialRemedy;
use sidekicks_contracts::provider::account::record::{
    BillingMode, DisplayLabel, PROVIDER_SIGN_IN_ATTEMPT_ID_MAX_LEN, ProviderAccountId,
};
use sidekicks_contracts::provider::id::ProviderId;
use sidekicks_contracts::wire::instant::{NotAnInstant, WireInstant};
use sidekicks_contracts::wire::text::FreeFormText;
use sidekicks_platforms::wsl::GuestCli;

use super::{CommandClient, one_line};
use crate::command_context::CommandContext;
use crate::confirmation::ConfirmationArgs;
use crate::connected_command::{MissingGateway, run_connected};
use crate::exit_codes::ExitCode;

mod credential;
mod registration;
mod sign_in;
mod usage;

type AttemptId = FreeFormText<PROVIDER_SIGN_IN_ATTEMPT_ID_MAX_LEN>;

/// Commands scoped to the providers on this computer.
#[derive(Debug, Subcommand)]
pub(crate) enum ProviderCommand {
    /// Manage provider accounts, sign-in and usage.
    Account(ProviderAccountArgs),
}

/// Provider account operations share one output mode.
#[derive(Debug, Args)]
pub(crate) struct ProviderAccountArgs {
    /// Write the result as JSON. Sign-in instructions go to standard error.
    #[arg(long, global = true)]
    json: bool,
    #[command(subcommand)]
    command: AccountCommand,
}

#[derive(Debug, Subcommand)]
enum AccountCommand {
    /// List provider accounts, their IDs and the current account for each provider.
    List {
        #[arg(value_parser = argument::<ProviderId>)]
        provider: Option<ProviderId>,
    },
    /// Register an account for sign-in or supply a token or API key.
    Register(Registration),
    /// Correct how an account pays or rename a token or API key account.
    Correct {
        #[arg(value_parser = argument::<ProviderAccountId>)]
        account_id: ProviderAccountId,
        /// Subscription, metered or unknown.
        #[arg(long, value_parser = argument::<BillingMode>, required_unless_present = "name")]
        billing: Option<BillingMode>,
        #[arg(long, value_parser = argument::<DisplayLabel>)]
        name: Option<DisplayLabel>,
    },
    /// Remove this registration and its saved sign-in.
    Remove {
        #[arg(value_parser = argument::<ProviderAccountId>)]
        account_id: ProviderAccountId,
        #[command(flatten)]
        confirmation: ConfirmationArgs,
    },
    /// Make this account current for new work and sessions following this provider.
    Switch {
        #[arg(value_parser = argument::<ProviderAccountId>)]
        account_id: ProviderAccountId,
    },
    /// Ask for a fresh health reading.
    Probe {
        #[arg(value_parser = argument::<ProviderAccountId>)]
        account_id: ProviderAccountId,
    },
    /// Sign in to an account or add one with --provider. Wait for the provider to finish.
    Login {
        #[command(flatten)]
        target: Target,
        /// Ask for a sign-in that can finish in another browser.
        #[arg(long)]
        no_browser: bool,
    },
    /// Submit the code shown by the sign-in page. Enter it when prompted or pipe it in.
    Code {
        #[arg(value_parser = argument::<AttemptId>)]
        attempt_id: AttemptId,
    },
    /// Cancel the sign-in started by login.
    Cancel {
        #[arg(value_parser = argument::<AttemptId>)]
        attempt_id: AttemptId,
    },
    /// Turn Keep accounts fresh on or off for all eligible accounts.
    Observe {
        #[arg(value_enum)]
        setting: Observation,
    },
    /// Show the saved quota reading for each limit and window of an account.
    Quota {
        #[arg(value_parser = argument::<ProviderAccountId>)]
        account_id: ProviderAccountId,
    },
    /// Show an account's spend or all accounts and the total for a provider.
    Spend {
        #[command(flatten)]
        target: Target,
        /// Inclusive start with time zone.
        #[arg(long, value_parser = instant)]
        from: Option<WireInstant>,
        /// Exclusive end with time zone.
        #[arg(long, value_parser = instant)]
        to: Option<WireInstant>,
        /// Break down the total by day or model.
        #[arg(long, value_parser = argument::<ProviderAccountUsageGrouping>)]
        group_by: Option<ProviderAccountUsageGrouping>,
    },
}

#[derive(Clone, Copy, Debug, ValueEnum)]
enum Observation {
    On,
    Off,
}

#[derive(Debug, Args)]
#[command(group(ArgGroup::new("token_details").args(["name", "replace"]).multiple(true)))]
struct Registration {
    #[arg(value_parser = argument::<ProviderId>)]
    provider: ProviderId,
    /// How the account pays. Use subscription, metered or unknown.
    #[arg(long, value_parser = argument::<BillingMode>)]
    billing: BillingMode,
    /// Make the account current for this provider.
    #[arg(long)]
    make_default: bool,
    /// Read a token or API key from a hidden prompt or standard input.
    #[arg(long, requires = "token_details")]
    token: bool,
    /// Name the new token or API key account.
    #[arg(long, requires = "token", value_parser = argument::<DisplayLabel>)]
    name: Option<DisplayLabel>,
    /// Supply a fresh token for this account, keeping its history.
    #[arg(long, requires = "token", value_parser = argument::<ProviderAccountId>)]
    replace: Option<ProviderAccountId>,
}

#[derive(Debug, Args)]
#[group(required = true, multiple = false)]
struct Target {
    #[arg(value_parser = argument::<ProviderAccountId>)]
    account_id: Option<ProviderAccountId>,
    #[arg(long, value_parser = argument::<ProviderId>)]
    provider: Option<ProviderId>,
}

/// Run one provider command. Refusals, cancellation and terminal failures reach the
/// program's error boundary. A declined removal prints nothing.
pub(crate) fn run_provider_command<Output: Write, ErrorOutput: Write>(
    command: &ProviderCommand,
    guest: Option<GuestCli>,
    context: &mut CommandContext<Output, ErrorOutput>,
) -> anyhow::Result<ExitCode> {
    let ProviderCommand::Account(args) = command;
    let prompt = &mut context.stderr;
    let (result, exit) = run_connected(
        &context.instance,
        guest,
        MissingGateway::Start,
        async |connection, cancel| {
            let client = CommandClient {
                guest,
                client: connection.client(),
                cancel,
                json: args.json,
            };
            let result = match &args.command {
                AccountCommand::List { provider } => {
                    registration::list(&client, provider.clone()).await?
                }
                AccountCommand::Register(args) => {
                    registration::register(&client, args, prompt).await?
                }
                AccountCommand::Correct {
                    account_id,
                    billing,
                    name,
                } => registration::correct(&client, account_id, *billing, name.clone()).await?,
                AccountCommand::Remove {
                    account_id,
                    confirmation,
                } => {
                    let removed =
                        registration::remove(&client, account_id, confirmation, prompt).await?;
                    return Ok((removed, ExitCode::Success));
                }
                AccountCommand::Switch { account_id } => {
                    registration::switch(&client, account_id).await?
                }
                AccountCommand::Probe { account_id } => {
                    registration::probe(&client, account_id).await?
                }
                AccountCommand::Login { target, no_browser } => {
                    let (result, exit) =
                        sign_in::login(&client, target, *no_browser, prompt).await?;
                    return Ok((Some(result), exit));
                }
                AccountCommand::Code { attempt_id } => {
                    let (result, exit) = sign_in::code(&client, attempt_id, prompt).await?;
                    return Ok((Some(result), exit));
                }
                AccountCommand::Cancel { attempt_id } => {
                    sign_in::cancel(&client, attempt_id).await?
                }
                AccountCommand::Observe { setting } => {
                    observe(&client, matches!(setting, Observation::On)).await?
                }
                AccountCommand::Quota { account_id } => usage::quota(&client, account_id).await?,
                AccountCommand::Spend {
                    target,
                    from,
                    to,
                    group_by,
                } => usage::spend(&client, target, from.clone(), to.clone(), *group_by).await?,
            };
            Ok((Some(result), ExitCode::Success))
        },
    )
    .map_err(describe_refusal)?;
    if let Some(line) = result {
        writeln!(context.stdout, "{line}")?;
        context.stdout.flush()?;
    }
    Ok(exit)
}

async fn observe(client: &CommandClient<'_>, enabled: bool) -> anyhow::Result<String> {
    let request = MachineSettingsUpdateRequest {
        change: MachineSettingsChange::KeepAccountsFresh(enabled),
    };
    let applied = client.call::<MachineSettingsUpdate>(&request).await?;
    // The rest of the settings can contain unrelated private data.
    let enabled = applied.settings.keep_accounts_fresh;
    client.render(&serde_json::json!({ "keepAccountsFresh": enabled }), |_| {
        let state = if enabled { "On" } else { "Off" };
        Ok(format!("Keep accounts fresh · {state}"))
    })
}

fn argument<T: DeserializeOwned>(text: &str) -> Result<T, Error> {
    T::deserialize(StrDeserializer::new(text))
}

fn instant(text: &str) -> Result<WireInstant, NotAnInstant> {
    WireInstant::try_from(text.to_owned())
}

// Keep the service's exit category. Only the service can decide which remedy applies
// or which sessions and waiting workflow steps prevent removal.
fn describe_refusal(error: anyhow::Error) -> anyhow::Error {
    let Some(ClientError::Remote(remote)) = error.downcast_ref::<ClientError>() else {
        return error;
    };
    if remote.is_refusal(RefusalCode::ProviderAccountSignInUnsupported) {
        return error
            .context("For a token or API key, use sidekicks provider account register --help");
    }
    if remote.is_refusal(RefusalCode::ProviderAccountInUse)
        && let Some(holders) = remote.details::<ProviderAccountInUseDetails>()
    {
        let ids = match holders {
            ProviderAccountInUseDetails::Sessions { session_ids } => session_ids
                .as_slice()
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>(),
            ProviderAccountInUseDetails::WaitingSteps { workflow_run_ids } => workflow_run_ids
                .as_slice()
                .iter()
                .map(ToString::to_string)
                .collect(),
        };
        return error.context(format!("Account in use · {}", ids.join(", ")));
    }
    if (remote.is_refusal(RefusalCode::ProviderAccountNotAuthenticated)
        || remote.is_refusal(RefusalCode::ProviderAccountCredentialHomeUnavailable))
        && let Some(details) = remote.details::<ProviderAccountRemedyDetails>()
    {
        let id = one_line(details.remedy.account_id().as_str());
        return error.context(match details.remedy {
            ProviderCredentialRemedy::SignIn { .. } => {
                format!("Run sidekicks provider account login {id}")
            }
            ProviderCredentialRemedy::PasteToken { .. } => {
                format!("Supply a fresh token with register --token --replace {id}")
            }
        });
    }
    error
}
