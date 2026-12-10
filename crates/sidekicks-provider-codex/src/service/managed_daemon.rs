//! Stopping Codex's own managed daemon on the person's Codex folder once nothing is loaded on it,
//! so the daemon's terminal service can take the folder: Codex's own
//! `codex app-server daemon stop`, which takes Codex's start lock itself, finds the daemon's
//! process from its own records and stops it on the grace the person's Codex settings give.
//! Codex's updater keeps running, as it does after the person's own stop.

use std::path::Path;

use sidekicks_platforms::Spawner;
use sidekicks_provider::spawned_version::ResolvedProviderExecutable;

use crate::service::command::run_codex_command_to_exit;
use crate::service::supervisor::start::compose_codex_native_launch;
use crate::session::errors::CodexError;

/// Codex's own stop of its managed daemon, as a person types it after `codex`.
const CODEX_MANAGED_DAEMON_STOP: [&str; 3] = ["app-server", "daemon", "stop"];

/// Stops Codex's managed daemon on the home `executable` was resolved for, with Codex's own stop
/// run on `spawner` in the daemon's working folder under `data_folder`. The caller holds no Codex
/// start lock, since the stop takes that lock itself; it ends when Codex's stop ends, which bounds
/// its own wait. Fails with `CodexError::Transport` when Codex's program cannot be found or the
/// stop fails, its cause in Codex's words.
pub(crate) async fn stop_codex_managed_daemon(
    spawner: &Spawner,
    data_folder: &Path,
    executable: &ResolvedProviderExecutable,
) -> Result<(), CodexError> {
    let arguments = Vec::from(CODEX_MANAGED_DAEMON_STOP.map(str::to_owned));
    let launch = compose_codex_native_launch(data_folder, executable, arguments)
        .await?
        .launch;
    run_codex_command_to_exit(spawner, launch)
        .await
        .map_err(|error| CodexError::Transport {
            detail: "Codex's managed daemon on the folder could not be stopped.".to_owned(),
            cause: Some(Box::new(error)),
        })
}
