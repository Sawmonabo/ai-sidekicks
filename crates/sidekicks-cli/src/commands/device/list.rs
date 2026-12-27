//! A single service reading includes the verified head for any subsequent change.

use std::collections::{HashMap, HashSet};

use sidekicks_contracts::device::{
    ControlPlaneSubscribe, ControlPlaneSubscribeRequest, DeviceListHeldReason, DeviceListReading,
    DeviceListUnreadReason,
};
use sidekicks_contracts::method_descriptor::EmptyPayload;
use sidekicks_contracts::trust_statement::TrustSigner;
use sidekicks_contracts::wire::instant::WireInstant;

use super::{CommandClient, CommandFailure, on_off, one_line};
use crate::local::LocalClock;

const DISPLACED: &str = "This computer is connected somewhere else too, so other devices cannot reach it. \
     Run sidekicks relay reconnect to connect here.";

/// Consume the first complete reading. The service owns both its ongoing account
/// subscription and the one-shot read when Remote Control is off.
pub(super) async fn read(client: &CommandClient<'_>) -> anyhow::Result<DeviceListReading> {
    let (_, mut feed) = client
        .subscribe::<ControlPlaneSubscribe>(&ControlPlaneSubscribeRequest::DeviceSubscribe {
            input: EmptyPayload {},
        })
        .await?;
    let reading = client
        .next(&mut feed)
        .await?
        .ok_or(CommandFailure::DeviceListUnavailable)?;
    if let DeviceListReading::Unread { reason, displaced } = &reading {
        let error = anyhow::Error::new(unread(*reason));
        return Err(if *displaced && !client.json {
            error.context(DISPLACED)
        } else {
            error
        });
    }
    Ok(reading)
}

/// Refuse an unread list without assuming that an account has no devices.
pub(super) fn unread(reason: DeviceListUnreadReason) -> CommandFailure {
    match reason {
        DeviceListUnreadReason::SignedOut => CommandFailure::DeviceSignInRequired,
        DeviceListUnreadReason::Unreachable => CommandFailure::DeviceListUnavailable,
    }
}

/// Render current and last-known presence distinctly. Never interpret a printed
/// label as an identifier when resolving pending revocations or their source.
pub(super) fn describe(reading: &DeviceListReading, here: &str) -> anyhow::Result<String> {
    let clock = LocalClock::read()?;
    let (list, as_of, replacements, displaced) = match reading {
        DeviceListReading::Live {
            list,
            key_replacements,
            displaced,
        } => (list, None, key_replacements, *displaced),
        DeviceListReading::Held {
            list,
            as_of,
            key_replacements,
            displaced,
            ..
        } => (list, Some(as_of), key_replacements, *displaced),
        DeviceListReading::Unread { reason, .. } => return Err(unread(*reason).into()),
    };
    let mut lines = Vec::new();
    if displaced {
        lines.push(DISPLACED.to_owned());
    } else if let DeviceListReading::Held {
        reason: DeviceListHeldReason::Unreachable,
        as_of,
        ..
    } = reading
    {
        lines.push(format!(
            "The relay cannot be reached. Last updated {}.",
            clock.date_and_time(as_of)
        ));
    }
    let presence = |online: bool, machine: bool, last_seen: Option<&WireInstant>| {
        let label = if machine { "Reachable" } else { "Connected" };
        match (online, as_of, last_seen) {
            (true, Some(when), _) => format!("{label} at {}", clock.date_and_time(when)),
            (true, None, _) if machine => label.to_owned(),
            (true, None, _) => "Connected now".to_owned(),
            (false, _, seen) => {
                let label = if machine {
                    "Not reachable"
                } else {
                    "Not connected"
                };
                seen.map_or_else(
                    || label.to_owned(),
                    |when| format!("{label} · Last seen {}", clock.date_and_time(when)),
                )
            }
        }
    };
    lines.push("Computers".to_owned());
    let mut computers = HashMap::new();
    let replaced = replacements
        .iter()
        .map(|change| change.machine_id.as_str())
        .collect::<HashSet<_>>();
    for row in &list.machines {
        let id = row.machine_id.as_str();
        let name = one_line(row.name.as_str());
        let local = if id == here { " · This computer" } else { "" };
        lines.push(format!("{name}{local} · {}", one_line(id)));
        lines.push(format!(
            "  {} · version {}",
            one_line(row.platform.as_str()),
            one_line(row.service_version.as_str())
        ));
        lines.push(format!(
            "  {} · Remote Control {}",
            presence(row.reachable, true, row.last_seen_at.as_ref()),
            on_off(row.remote_control)
        ));
        if replaced.contains(id) {
            lines.push(format!(
                "  The key for {name} changed. The old key no longer works."
            ));
        }
        computers.insert(id, name);
    }
    if list.machines.is_empty() {
        lines.push("No computers".to_owned());
    }

    let revoked = list
        .devices
        .iter()
        .filter(|row| row.revoked_at.is_some())
        .map(|row| (row.device_id.as_str(), one_line(row.name.as_str())))
        .collect::<HashMap<_, _>>();
    lines.push("\nDevices".to_owned());
    if list.devices.len() == revoked.len() {
        lines.push("No linked devices".to_owned());
    }
    for removed in [false, true] {
        if removed && !revoked.is_empty() {
            lines.push("\nRevoked".to_owned());
        }
        for row in list
            .devices
            .iter()
            .filter(|row| row.revoked_at.is_some() == removed)
        {
            lines.push(format!(
                "{} · {}",
                one_line(row.name.as_str()),
                one_line(row.device_id.as_str())
            ));
            let version = row
                .app_version
                .as_ref()
                .map_or_default(|v| format!(" · version {}", one_line(v.as_str())));
            lines.push(format!(
                "  {}{version} · Linked {}",
                one_line(row.platform.as_str()),
                clock.date_and_time(&row.linked_at)
            ));
            if let Some(when) = &row.revoked_at {
                lines.push(format!("  Revoked {}", clock.date_and_time(when)));
                for machine in &row.revoke_pending_on_machine_ids {
                    let name = computers
                        .get(machine.as_str())
                        .cloned()
                        .unwrap_or_else(|| one_line(machine.as_str()));
                    lines.push(format!("  {name} drops it when it next connects."));
                }
            } else {
                lines.push(format!(
                    "  {}",
                    presence(row.connected, false, row.last_seen_at.as_ref())
                ));
                if row.seen_in_two_places {
                    lines.push(
                        "  Seen in two places at once. Revoke it if you did not expect this."
                            .to_owned(),
                    );
                }
                if let TrustSigner::Device { device_id } = &row.linked_by
                    && let Some(name) = revoked.get(device_id.as_str())
                {
                    lines.push(format!(
                        "  Linked from {name}, which you revoked. \
                         Revoke it if that device was lost."
                    ));
                }
            }
        }
    }
    Ok(lines.join("\n"))
}
