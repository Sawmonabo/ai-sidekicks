//! Shared names in the session pack. A provider's own names stay bare and each plugin gets
//! its own namespace, so an imported skill never shadows a provider's command.

/// The namespace shared by the app's own agents and skills.
pub const OWN_PLUGIN: &str = "sidekicks";

/// The name a provider reports after loading a plugin member.
pub fn packed_name(plugin: &str, name: &str) -> String {
    format!("{plugin}:{name}")
}
