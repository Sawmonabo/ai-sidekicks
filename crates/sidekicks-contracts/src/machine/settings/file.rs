//! A settings file may omit defaulted keys and keep a pending choice private to the writer.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize, Serializer};
use serde_json::{Map, Value};

use super::{MachineSettings, PENDING_LEAD_SESSION_KEY, REMOTE_CONTROL_APPROVALS_KEY};
use crate::account::sign_in::AccountSelection;
use crate::machine::id::MachineId;
use crate::session::id::SessionId;
use crate::trust_statement::MachineIdentityKey;
use crate::wire::{NullableSchema, nullable};

/// A machine's account at one issuer. Contains no credentials.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RemoteControlOwner {
    /// The computer enrolled by this grant.
    pub machine_id: MachineId,
    /// The user and issuer against which the machine must authenticate.
    pub account: AccountSelection,
}

/// The relay displaced this copy of an enrolled key until the person chooses Connect here.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct DisplacedRelay {
    /// The machine and signed-in account for which the relay refused automatic reconnect.
    pub owner: RemoteControlOwner,
    /// The registered public identity key. Replacement keys do not inherit this hold.
    pub key: MachineIdentityKey,
}

/// Only a matching signed-in account may resume access or settle an outstanding turn-off.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RemoteControlApprovals {
    /// The sole owner who approved the current switch.
    #[serde(deserialize_with = "nullable")]
    #[schemars(with = "NullableSchema<RemoteControlOwner>")]
    pub active: Option<RemoteControlOwner>,
    /// Distinct prior approvals whose issuers have not yet confirmed access is off.
    pub pending_off: Vec<RemoteControlOwner>,
    /// A hold lasts across service starts and reauthentication to the same account.
    pub displaced: Vec<DisplacedRelay>,
}

impl RemoteControlApprovals {
    /// Retain this computer's approval until its issuer has acknowledged the turn-off.
    pub fn disable(&mut self) {
        if let Some(owner) = self.active.take()
            && !self.pending_off.contains(&owner)
        {
            self.pending_off.push(owner);
        }
    }
}

/// Only `settings` travels to clients. A pending choice survives unrelated writes and repairs.
#[derive(Default)]
pub struct StoredMachineSettings {
    /// Settings that can be read and changed by clients.
    pub settings: MachineSettings,
    /// The latest explicit effort awaiting a model, held on this session's lead binding.
    pub pending_lead_session: Option<SessionId>,
    /// Local receipts. Only the switch itself is public.
    pub remote_approvals: RemoteControlApprovals,
}

impl Serialize for StoredMachineSettings {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let approvals = self.remote_approvals != RemoteControlApprovals::default();
        if self.pending_lead_session.is_none() && !approvals {
            return self.settings.serialize(serializer);
        }
        let mut file = serde_json::to_value(&self.settings).map_err(serde::ser::Error::custom)?;
        if let Some(session) = self.pending_lead_session {
            file[PENDING_LEAD_SESSION_KEY] =
                serde_json::to_value(session).map_err(serde::ser::Error::custom)?;
        }
        if approvals {
            file[REMOTE_CONTROL_APPROVALS_KEY] =
                serde_json::to_value(&self.remote_approvals).map_err(serde::ser::Error::custom)?;
        }
        file.serialize(serializer)
    }
}

/// Why the machine's settings file was refused whole.
#[derive(Debug, thiserror::Error)]
pub enum MachineSettingsFileFault {
    /// Settings and account policies require named fields, including both opt-ins.
    #[error("machine settings and account policies must be JSON objects")]
    ExpectedObject,
    /// Its JSON does not match the file's shape: an unknown key or a value out of shape.
    #[error("the machine settings file does not match its shape")]
    Shape(#[from] serde_json::Error),
    /// A value breaks a rule its shape cannot hold, such as two entries for one place.
    #[error("the machine settings file breaks a rule its shape cannot hold")]
    Rules(#[from] garde::Report),
}

/// Reads the file's parsed JSON as settings: a missing key takes its default, and an unknown key,
/// a value out of shape or a broken rule refuses the whole file with [`MachineSettingsFileFault`],
/// which the service then repairs from the file's last good copy, or with the defaults.
pub fn parse_machine_settings_file(
    file: Value,
) -> Result<StoredMachineSettings, MachineSettingsFileFault> {
    let Value::Object(mut stored) = file else {
        return Err(MachineSettingsFileFault::ExpectedObject);
    };
    // Serde also accepts positional arrays for structs. Require explicit names for both opt-ins.
    if let Some(Value::Array(policies)) = stored.get("accountSwitching")
        && policies.iter().any(|policy| !policy.is_object())
    {
        return Err(MachineSettingsFileFault::ExpectedObject);
    }
    // Take only the known disk members. The regular schema still rejects every unknown key.
    let remote_approvals = stored
        .remove(REMOTE_CONTROL_APPROVALS_KEY)
        .map(serde_json::from_value::<RemoteControlApprovals>)
        .transpose()?
        .unwrap_or_default();
    let pending_lead_session = stored
        .remove(PENDING_LEAD_SESSION_KEY)
        .map(serde_json::from_value::<SessionId>)
        .transpose()?;
    let mut merged = serde_json::to_value(MachineSettings::default())?;
    if let Value::Object(defaults) = &mut merged {
        over_defaults(defaults, stored);
    }
    let settings = serde_json::from_value(merged)?;
    garde::Validate::validate(&settings)?;
    Ok(StoredMachineSettings {
        settings,
        pending_lead_session,
        remote_approvals,
    })
}

/// Lays what the file holds over the defaults, member by member and group by group, so a key the
/// file lacks reads as its default. A key the defaults do not know is carried over, so the strict
/// read refuses it.
fn over_defaults(defaults: &mut Map<String, Value>, stored: Map<String, Value>) {
    for (key, stored_value) in stored {
        match (defaults.get_mut(&key), stored_value) {
            (Some(Value::Object(default_group)), Value::Object(stored_group)) => {
                over_defaults(default_group, stored_group);
            }
            (_, stored_value) => {
                defaults.insert(key, stored_value);
            }
        }
    }
}
