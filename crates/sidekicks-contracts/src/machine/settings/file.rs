//! The settings file accepts a subset of the keys a live reading carries.

use serde_json::{Map, Value};

use super::MachineSettings;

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
    file: Value,
) -> Result<MachineSettings, MachineSettingsFileFault> {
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
    Ok(settings)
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
