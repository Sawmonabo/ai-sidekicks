//! The caller a provider's hook starts: the daemon's own program, run by a hook command from the
//! shell of a provider service the daemon holds a connection to. Such a caller descends from that
//! service, which the agent-descendant check refuses, so it is told apart by its whole chain, each
//! link pinned.

use std::io;

use sidekicks_platforms::{PinnedProcess, RunningProgramPath, read_running_program_path};

use crate::caller_process::contract::CallerProcessReader;
use crate::caller_process::provider_services::HookService;

/// Returns the driver if the pinned chain runs the installed daemon program under a shell
/// of a verified service. An ended link or replaced program fails the match, and read errors
/// propagate.
pub(super) async fn caller_hook_provider(
    reader: &dyn CallerProcessReader,
    caller: PinnedProcess,
    parent: PinnedProcess,
    service: HookService<'_>,
) -> io::Result<Option<&'static str>> {
    if caller.id() == parent.id()
        || caller.id() == service.ancestor.id()
        || parent.id() == service.ancestor.id()
    {
        return Ok(None);
    }
    // The read resolves the program's links on disk, so it runs on the blocking pool.
    let daemon_program = tokio::task::spawn_blocking(read_running_program_path)
        .await
        .map_err(io::Error::other)??;
    let RunningProgramPath::OnDisk(daemon_program) = daemon_program else {
        return Ok(None);
    };
    if reader.read_program_path(caller).await?.as_ref() != Some(&daemon_program) {
        return Ok(None);
    }
    let Some(parent_program) = reader.read_program_path(parent).await? else {
        return Ok(None);
    };
    let Some(service_program) = reader.read_program_path(service.ancestor.clone()).await? else {
        return Ok(None);
    };
    // The command wrapper runs the daemon program. A command child may run the service program.
    if parent_program == daemon_program || parent_program == service_program {
        return Ok(None);
    }
    service.verified_provider().await
}
