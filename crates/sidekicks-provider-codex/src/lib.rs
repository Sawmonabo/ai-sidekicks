//! Codex's driver over the shared provider crate, run on the one shared Codex app-server every
//! session reaches by its socket, with the app-server protocol types the build script generates
//! from the vendored schema bundle. Only the daemon builds it, from its table of providers.

use std::sync::Arc;

use sidekicks_provider::driver::contract::ProviderDriver;
use sidekicks_provider::driver::contract::account::HelperModeAccountLegs;
use sidekicks_provider::driver::{DriverServices, HelperModeServices};

use crate::lifecycle::CodexDriver;

mod account;
mod agent_list;
mod app_server_protocol;
mod attachments;
mod auth_status;
mod calibration;
mod capabilities;
mod capability_probe;
mod commands;
mod compaction;
mod config_read;
mod daybreak;
mod delivery;
mod descriptor;
mod driver;
mod event_normalizer;
mod exec_relay;
mod exec_turn;
mod goals;
mod hand_over;
mod hooks;
mod input_limit;
mod intervention;
mod lifecycle;
mod mcp;
mod messages;
mod model_windows;
mod native_program;
mod notification_routing;
mod output_speed;
mod permission_level;
mod plugins;
mod pricing;
mod privacy;
mod rate_limits;
mod realtime;
mod release_notes;
mod rules;
mod run;
mod self_update;
mod server_requests;
mod service;
mod session;
mod session_pack;
mod shells;
mod skills;
mod telemetry;
mod terminal_session;
mod thread;
mod token_usage;
mod toml_input;
mod tools;
mod transport;
mod turn_evidence;
mod usage_limit_signal;
mod version;
mod web_search;
mod written_names;

#[cfg(any(test, feature = "test-support"))]
pub use service::supervisor::test_service::{
    CodexServiceScript, CodexServiceStandIn, CodexServicesBeside, RESUMED_TURN_NAME,
    StandInConnection, serve_as_codex_service_stand_in, stand_in_codex_service,
    write_codex_service_script,
};

pub use self::calibration::store::CODEX_CALIBRATION_STATEMENT_CAPACITY;
pub use self::descriptor::DESCRIPTOR;
pub use self::hooks::command::select_agent_command;
pub use self::rules::serve_rule_files;
pub use self::service::registry::steps::guest_steps;
pub use self::service::{has_recorded_services, stop_recorded_services};

/// Builds the Codex driver over the shared services; it stores handles and does no I/O.
pub fn build(services: &DriverServices) -> Arc<dyn ProviderDriver> {
    Arc::new(CodexDriver::new(services))
}

/// Builds Codex's helper-mode account legs over `services`; they hold handles and do no I/O.
pub fn helper_mode_account_legs(services: &HelperModeServices) -> Arc<dyn HelperModeAccountLegs> {
    Arc::new(account::helper_mode::CodexHelperModeLegs::new(services))
}
