//! The Codex app-server services: one per credential home in the registry, each run by its
//! supervisor, with its command line, its process and the record a later daemon finds it again
//! from, the build it runs, Codex's start lock and managed daemon, the home's socket link, the
//! short commands run beside it, its config warnings, its thread index, its asks, the listing of
//! hooks, the trust of the terminal service's hooks, the switching service's sign-in and the
//! telemetry switches of each kind of home.

pub(super) mod asks;
pub(super) mod command;
pub(super) mod command_line;
mod config_warnings;
pub(super) mod home;
pub(super) mod hook_listing;
mod managed_daemon;
mod process;
pub(super) mod program;
pub(super) mod record;
pub(super) mod registry;
pub(super) mod socket_link;
mod start_lock;
pub(super) mod supervisor;
pub(super) mod switching;
pub(super) mod telemetry_switches;
pub(super) mod threads;
pub(super) mod trust;
