//! Device operations use the local service's verified account list and signing key.

use std::io::{self, IsTerminal as _, Write};

use clap::{Args, Subcommand};
use serde::de::DeserializeOwned;
use sidekicks_client::error::ClientError;
use sidekicks_contracts::device::{
    ControlPlaneCall, ControlPlaneCallRequest as Request, ControlPlaneCallResponse, DeviceEntry,
    DeviceForgetRequest, DeviceListReading, DeviceListSnapshot, DisableMachine, MachineEntry,
    RenameDevice, RenameMachine, RevokeDevice,
};
use sidekicks_contracts::machine::registration::MachineRemoteControlResponse;
use sidekicks_contracts::machine::settings::{
    MachineSettingsChange, MachineSettingsUpdate, MachineSettingsUpdateRequest,
};
use sidekicks_contracts::method_descriptor::EmptyPayload;
use sidekicks_contracts::trust_statement::{TrustName, TrustStatementHash};
use sidekicks_contracts::wire::AnyValue;
use sidekicks_contracts::wire::text::is_blank;
use sidekicks_platforms::wsl::GuestCli;

use super::{CommandClient, OnOff, on_off, one_line, write_line};
use crate::command_context::CommandContext;
use crate::commands::daemon::start::start_if_needed;
use crate::confirmation::{ConfirmationArgs, confirm};
use crate::connected_command::{MissingGateway, run_connected};
use crate::exit_codes::{CommandFailure, ExitCode};

mod link;
mod list;

enum Card<'a> {
    Machine(&'a MachineEntry),
    Device(&'a DeviceEntry),
}

/// The device commands and their shared output mode.
#[derive(Debug, Args)]
pub(crate) struct DeviceArgs {
    /// Print the list or the final receipt as JSON. Linking still compares both screens.
    #[arg(long, global = true)]
    json: bool,
    #[command(subcommand)]
    command: DeviceCommand,
}

#[derive(Debug, Subcommand)]
enum DeviceCommand {
    /// List this account's computers and linked devices.
    List,
    /// Scan a code on the new device and compare six digits in this terminal.
    Link,
    /// Give a computer or device a new name. Quote names containing spaces.
    Rename {
        name_or_id: String,
        new_name: String,
    },
    /// End a device's access on every computer.
    Revoke {
        name_or_id: String,
        #[command(flatten)]
        confirmation: ConfirmationArgs,
    },
    /// Remove a revoked device from the list. Its key stays revoked.
    Forget { name_or_id: String },
    /// Turn Remote Control on or off here, or off on another computer.
    #[command(allow_missing_positional = true)]
    Reach {
        /// All words before the final off form the computer name.
        computer: Vec<String>,
        #[arg(value_enum)]
        setting: OnOff,
    },
}

/// Apply local-only rules before opening the connection. Propagate service, terminal and
/// cancellation failures. The only automatic start here is for this computer's own switch.
pub(crate) fn run_device_command<Output: Write, ErrorOutput: Write>(
    args: &DeviceArgs,
    guest: Option<GuestCli>,
    context: &mut CommandContext<Output, ErrorOutput>,
) -> anyhow::Result<ExitCode> {
    let prompt = &mut context.stderr;
    let missing = match &args.command {
        DeviceCommand::Link if !io::stdin().is_terminal() || !io::stderr().is_terminal() => {
            return Err(CommandFailure::DeviceLinkTerminal.into());
        }
        DeviceCommand::Reach { computer, setting } if computer.is_empty() => {
            if guest.is_none() {
                start_if_needed(&context.instance, prompt)?;
            }
            MissingGateway::Reach {
                enabled: matches!(setting, OnOff::On),
                json: args.json,
            }
        }
        DeviceCommand::Reach {
            setting: OnOff::On, ..
        } => {
            return Err(CommandFailure::ReachOnlyHere.into());
        }
        DeviceCommand::Link
        | DeviceCommand::List
        | DeviceCommand::Rename { .. }
        | DeviceCommand::Revoke { .. }
        | DeviceCommand::Forget { .. }
        | DeviceCommand::Reach {
            setting: OnOff::Off,
            ..
        } => MissingGateway::Start,
    };
    let result = run_connected(
        &context.instance,
        guest,
        missing,
        async |connection, cancel| {
            let client = CommandClient {
                guest,
                client: connection.client(),
                cancel,
                json: args.json,
            };
            execute(
                &client,
                &args.command,
                connection.initialize_response().device_id.as_str(),
                prompt,
            )
            .await
        },
    )
    .map_err(|mut error| {
        if matches!(args.command, DeviceCommand::Reach { .. })
            && let Some(ClientError::Remote(remote)) = error.downcast_mut::<ClientError>()
        {
            remote.message = format!("Couldn’t change Remote Control · {}", remote.message);
        }
        error
    })?;
    write_line(&mut context.stdout, &result)?;
    Ok(ExitCode::Success)
}

async fn selection(
    client: &CommandClient<'_>,
) -> anyhow::Result<(DeviceListSnapshot, TrustStatementHash)> {
    let list = match list::read(client).await? {
        DeviceListReading::Live { list, .. } | DeviceListReading::Held { list, .. } => list,
        DeviceListReading::Unread { reason, .. } => return Err(list::unread(reason).into()),
    };
    let head = list
        .statement_head
        .clone()
        .ok_or(CommandFailure::DeviceMissing)?;
    Ok((list, head))
}

fn describe_switch(
    client: &CommandClient<'_>,
    reply: &MachineRemoteControlResponse,
) -> anyhow::Result<String> {
    client.render(reply, |applied| {
        Ok(format!("Remote Control {}", on_off(applied.enabled)))
    })
}

fn unique<T>(mut matches: impl Iterator<Item = T>) -> Result<T, CommandFailure> {
    let first = matches.next().ok_or(CommandFailure::DeviceMissing)?;
    if matches.next().is_some() {
        return Err(CommandFailure::DeviceAmbiguous);
    }
    Ok(first)
}

fn machines<'a>(
    list: &'a DeviceListSnapshot,
    target: &'a str,
) -> impl Iterator<Item = &'a MachineEntry> {
    list.machines
        .iter()
        .filter(move |row| row.machine_id.as_str() == target || row.name.as_str() == target)
}

fn devices<'a>(
    list: &'a DeviceListSnapshot,
    target: &'a str,
    revoked: bool,
) -> impl Iterator<Item = &'a DeviceEntry> {
    list.devices.iter().filter(move |row| {
        row.revoked_at.is_some() == revoked
            && (row.device_id.as_str() == target || row.name.as_str() == target)
    })
}

async fn execute(
    client: &CommandClient<'_>,
    command: &DeviceCommand,
    here: &str,
    prompt: &mut impl Write,
) -> anyhow::Result<String> {
    let (request, line) = match command {
        DeviceCommand::Link => return link::link(client, prompt).await,
        DeviceCommand::List => {
            let reading = list::read(client).await?;
            return client.render(&reading, |value| list::describe(value, here));
        }
        DeviceCommand::Reach { computer, setting } if computer.is_empty() => {
            let updated = client
                .call::<MachineSettingsUpdate>(&MachineSettingsUpdateRequest {
                    change: MachineSettingsChange::RemoteControl(matches!(setting, OnOff::On)),
                })
                .await?;
            return describe_switch(
                client,
                &MachineRemoteControlResponse {
                    enabled: updated.settings.remote_control,
                },
            );
        }
        DeviceCommand::Rename {
            name_or_id,
            new_name,
        } => {
            let (list, statement_head) = selection(client).await?;
            let card = unique(
                machines(&list, name_or_id)
                    .map(Card::Machine)
                    .chain(devices(&list, name_or_id, false).map(Card::Device)),
            )?;
            if is_blank(new_name) {
                return client.render(&EmptyPayload {}, |_| Ok("Name unchanged".to_owned()));
            }
            let name = TrustName::new(new_name.clone()).map_err(|error| {
                CommandFailure::InputInvalid("device rename", error.to_string())
            })?;
            let request = match card {
                Card::Machine(row) => Request::MachineRename {
                    input: RenameMachine {
                        machine_id: row.machine_id.clone(),
                        name,
                        statement_head,
                    },
                },
                Card::Device(row) => Request::DeviceRename {
                    input: RenameDevice {
                        device_id: row.device_id.clone(),
                        name,
                        statement_head,
                    },
                },
            };
            (request, format!("Renamed to {}", one_line(new_name)))
        }
        DeviceCommand::Revoke {
            name_or_id,
            confirmation,
        } => {
            let (list, statement_head) = selection(client).await?;
            let row = unique(devices(&list, name_or_id, false))?;
            let name = one_line(row.name.as_str());
            if !confirm(
                &format!("Revoke {name}?"),
                confirmation,
                prompt,
                client.cancel,
            )
            .await?
            {
                return client.render(&serde_json::json!({"revoked": false}), |_| {
                    Ok("Access unchanged".to_owned())
                });
            }
            (
                Request::DeviceRevoke {
                    input: RevokeDevice {
                        device_id: row.device_id.clone(),
                        statement_head,
                    },
                },
                format!("Revoked {name}"),
            )
        }
        DeviceCommand::Forget { name_or_id } => {
            let (list, statement_head) = selection(client).await?;
            let row = unique(devices(&list, name_or_id, true))?;
            (
                Request::DeviceForget {
                    input: DeviceForgetRequest {
                        device_id: row.device_id.clone(),
                        statement_head,
                    },
                },
                format!("Forgot {}", one_line(row.name.as_str())),
            )
        }
        DeviceCommand::Reach {
            computer,
            setting: OnOff::Off,
        } => {
            let target = computer.join(" ");
            let (list, statement_head) = selection(client).await?;
            let row = unique(machines(&list, &target))?;
            if row.machine_id.as_str() == here {
                return Err(CommandFailure::InputInvalid(
                    "device reach",
                    "Run sidekicks device reach off on this computer".to_owned(),
                )
                .into());
            }
            let reply = forward(
                client,
                &Request::MachineRemoteControlUpdate {
                    input: DisableMachine {
                        machine_id: row.machine_id.clone(),
                        statement_head,
                    },
                },
            )
            .await?;
            return describe_switch(client, &reply);
        }
        DeviceCommand::Reach {
            setting: OnOff::On, ..
        } => return Err(CommandFailure::ReachOnlyHere.into()),
    };
    let receipt: EmptyPayload = forward(client, &request).await?;
    client.render(&receipt, |_| Ok(line))
}

// Only the selected procedure determines the result type. A malformed reply may
// contain the single-use link, so never surface a JSON decoder's excerpt.
async fn forward<T: DeserializeOwned>(
    client: &CommandClient<'_>,
    request: &Request,
) -> anyhow::Result<T> {
    let ControlPlaneCallResponse(AnyValue(value)) =
        client.call::<ControlPlaneCall>(request).await?;
    serde_json::from_value(value)
        .map_err(|error| anyhow::anyhow!("Invalid device response · {:?}", error.classify()))
}
