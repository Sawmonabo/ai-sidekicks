//! A settings file may omit defaulted keys and keep a pending choice private to the writer.

use serde::{Serialize, Serializer};
use serde_json::{Map, Value};

use super::{MachineSettings, PENDING_LEAD_SESSION_KEY};
use crate::session::id::SessionId;

/// Only `settings` travels to clients. A pending choice survives unrelated writes and repairs.
#[derive(Default)]
pub struct StoredMachineSettings {
    /// Settings that can be read and changed by clients.
    pub settings: MachineSettings,
    /// The latest explicit effort awaiting a model, held on this session's lead binding.
    pub pending_lead_session: Option<SessionId>,
}

impl Serialize for StoredMachineSettings {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let Some(session) = self.pending_lead_session else {
            return self.settings.serialize(serializer);
        };
        let mut file = serde_json::to_value(&self.settings).map_err(serde::ser::Error::custom)?;
        file[PENDING_LEAD_SESSION_KEY] =
            serde_json::to_value(session).map_err(serde::ser::Error::custom)?;
        file.serialize(serializer)
    }
}

/// Why the machine's settings file was refused whole.
#[derive(Debug, thiserror::Error)]
pub enum MachineSettingsFileFault {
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
    mut file: Value,
) -> Result<StoredMachineSettings, MachineSettingsFileFault> {
    // Take only the known disk member. The regular schema still rejects every unknown key.
    let pending_lead_session = file
        .as_object_mut()
        .and_then(|fields| fields.remove(PENDING_LEAD_SESSION_KEY))
        .map(serde_json::from_value::<SessionId>)
        .transpose()?;
    let settings: MachineSettings = if let Value::Object(stored) = file {
        let mut merged = serde_json::to_value(MachineSettings::default())?;
        if let Value::Object(defaults) = &mut merged {
            over_defaults(defaults, stored);
        }
        serde_json::from_value(merged)?
    } else {
        serde_json::from_value(file)?
    };
    garde::Validate::validate(&settings)?;
    Ok(StoredMachineSettings {
        settings,
        pending_lead_session,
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
