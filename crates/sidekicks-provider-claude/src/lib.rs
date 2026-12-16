//! Claude Code's driver over the shared provider crate, with its descriptor and its helper-mode
//! account legs; only the daemon builds it, from its table of providers.

use crate::lifecycle::ClaudeDriver;
use sidekicks_provider::driver::contract::ProviderDriver;
use sidekicks_provider::driver::contract::account::HelperModeAccountLegs;
use sidekicks_provider::driver::{DriverServices, HelperModeServices};
use std::sync::Arc;

mod account;
mod agent_list;
mod agent_sdk;
mod attachments;
mod capabilities;
mod capability_probe;
mod cloud;
mod command_shape;
mod compaction;
mod delivery;
mod descriptor;
mod dictation;
mod driver;
mod event_normalizer;
mod frame_routing;
mod goals;
mod hand_over;
mod handshake_register;
mod hooks;
mod inbox;
mod intervention;
mod lifecycle;
pub use lifecycle::sandbox::guest_steps;
mod live_sessions;
mod mcp;
mod output_speed;
mod plugin_list;
mod plugins;
mod pricing;
mod rate_limit_windows;
mod release_notes;
mod run;
mod self_update;
mod session;
mod session_pack;
mod settings_rows;
mod skills;
mod spawn;
mod spent_retries_signal;
mod standalone_sessions;
mod telemetry;
mod terminal_plugin;
mod tools;
mod turn_evidence;
mod version;
mod written_names;

pub use self::descriptor::DESCRIPTOR;
pub use self::session::rules::serve_rule_files;

/// Builds the Claude Code driver over the shared services; it stores handles and does no I/O.
pub fn build(services: &DriverServices) -> Arc<dyn ProviderDriver> {
    Arc::new(ClaudeDriver::new(services))
}

/// Builds Claude Code's helper-mode account legs over `services`; they hold handles and do no I/O.
pub fn helper_mode_account_legs(services: &HelperModeServices) -> Arc<dyn HelperModeAccountLegs> {
    Arc::new(account::helper_mode::ClaudeHelperModeLegs::new(services))
}
