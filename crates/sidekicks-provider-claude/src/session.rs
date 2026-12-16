//! What the Claude Code driver keeps per session: its slot, its process and what it writes, Claude
//! Code's own settings, plan and conversation files, the standing rules, permission level and
//! permission mode it keeps, the posture its process was started with, the transport to that
//! process and its pending control requests, its in-process tool-server calls, the commands the
//! daemon answers itself, its name, the figures read once per build, the settings Claude Code
//! ignores, the person's own files as a process on an account's folder names them, the hooks its
//! process lists, what its processes showed the inspector, the purge of its conversations, its
//! Ultracode switch, its MCP servers' readings, the reading of its `Auto memory` switch, the read
//! of its account's connectors and organization servers, the read of its commands and agents at
//! rest, and the errors a session raises.

pub(super) mod account_servers;
pub(super) mod added_folders;
pub(super) mod answered_commands;
pub(super) mod arrivals;
pub(super) mod context_reading;
pub(crate) mod control_requests;
pub(super) mod controls;
pub(crate) mod conversation_file;
pub(super) mod conversation_home;
pub(crate) mod distribution;
pub(crate) mod errors;
pub(super) mod establishment;
pub(super) mod frame_observation;
pub(super) mod hook_listing;
pub(super) mod idle_sleep;
pub(super) mod ignored_settings;
pub(super) mod inspector_reads;
pub(super) mod mcp_server_readings;
pub(super) mod memory;
pub(super) mod model_figures;
pub(super) mod naming;
pub(super) mod permission_level;
pub(super) mod permission_mode;
pub(super) mod permissions;
pub(super) mod person_files;
mod plan_files;
pub(super) mod posture;
pub(super) mod process;
pub(super) mod purge;
pub(super) mod reply_reserve;
pub(super) mod restart;
pub(super) mod resting_listing;
pub(super) mod rules;
#[cfg(test)]
pub(super) mod scripted;
pub(super) mod settings_file;
pub(super) mod slots;
pub(super) mod state;
pub(super) mod tool_server_calls;
pub(crate) mod transport;
pub(super) mod ultracode;
pub(super) mod waiting_changes;
