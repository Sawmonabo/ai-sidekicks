//! The Codex app-server services: one per credential home in the registry, each run by its
//! supervisor, with its command line, its process and the record a later daemon finds it again
//! from, the build it runs, Codex's start lock and managed daemon, the home's socket link, the
//! short commands run beside it, its config warnings, its thread index, its asks, the listing of
//! hooks, the trust of the terminal service's hooks, the switching service's sign-in and the
//! telemetry switches of each kind of home.

use std::io;
use std::path::Path;

use futures::FutureExt as _;
use futures::future::BoxFuture;
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::daemon_stop::RecordedServicesStopError;

use self::supervisor::start::kept_records::stop::{KeptServicesStop, stop_kept_services};

pub(super) mod asks;
pub(super) mod command;
pub(super) mod command_line;
mod config_warnings;
pub(super) mod home;
pub(super) mod hook_listing;
pub(super) mod process;
pub(super) mod program;
pub(super) mod record;
pub(super) mod registry;
pub(super) mod socket_link;
pub(super) mod sqlite;
mod start_lock;
pub(super) mod supervisor;
pub(super) mod switching;
pub(super) mod telemetry_switches;
pub(super) mod threads;
pub(super) mod trust;

/// Ends, with no daemon running, every lasting Codex service a record under `data_folder` still
/// names, the terminal service's, each account home's and the switching home's, a draining one
/// too, and removes each record. Fails with every failure met, every other record still settled.
pub fn stop_recorded_services(
    data_folder: &Path,
) -> BoxFuture<'static, Result<(), RecordedServicesStopError>> {
    let data_folder = data_folder.to_owned();
    async move {
        // No daemon runs, so no live service holds a record.
        let failures = stop_kept_services(data_folder, KeptServicesStop::Erase, &[]).await;
        if failures.is_empty() {
            return Ok(());
        }
        Err(RecordedServicesStopError {
            failures: failures.into_iter().map(DriverError::from).collect(),
        })
    }
    .boxed()
}

/// Whether the data folder holds a lasting service record. Fails when it cannot be listed.
pub fn has_recorded_services(data_folder: &Path) -> io::Result<bool> {
    record::one_recorded_file_per_folder(data_folder).map(|files| !files.is_empty())
}
