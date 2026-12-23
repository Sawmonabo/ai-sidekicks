//! Finds the daemon's children by the nonce in their environment, for children whose process the
//! daemon never recorded and for descendants that left their parent's tree. A system that shows no
//! other process's environment leaves the search empty, and the registry alone defends there.
//! macOS hides the start environment of its own restricted programs, such as `/bin/zsh`, from the
//! search, so a shell that took its terminal as the daemon died, never recorded, is invisible to
//! it; the `shell` mode's check of the daemon that started it keeps such a shell from starting.

use std::collections::{HashMap, HashSet};
use std::io;

use sidekicks_platforms::{
    PinnedProcess, list_user_process_ids, pin_running_process, read_process_start,
};

use super::SPAWN_NONCE_ENVIRONMENT_NAME;

/// Whether an ended child has a surviving descendant. A failed listing is not proof of exit.
pub async fn is_carried(nonce: String) -> io::Result<bool> {
    Ok(!carriers(nonce).await?.is_empty())
}

/// Lists candidates for a single launch. Pin and recheck each before sending a signal.
pub(super) async fn carriers(nonce: String) -> io::Result<Vec<u32>> {
    tokio::task::spawn_blocking(move || {
        Ok(search(&HashSet::from([nonce.as_str()]))?
            .into_keys()
            .collect())
    })
    .await?
}

/// Reads the environment of each process this user runs, once, and answers which of `nonces`
/// each carries, by process id; empty where the system shows no other process's environment.
/// Blocks on the reads; a process or a listing that cannot be read is logged and skipped.
pub fn find_processes_carrying_nonces(nonces: &HashSet<&str>) -> HashMap<u32, String> {
    search(nonces).unwrap_or_else(|error| {
        tracing::warn!(
            error = &error as &(dyn std::error::Error + 'static),
            "This user's processes could not be listed for the nonce search."
        );
        HashMap::new()
    })
}

fn search(nonces: &HashSet<&str>) -> io::Result<HashMap<u32, String>> {
    if nonces.is_empty() {
        return Ok(HashMap::new());
    }
    match list_user_process_ids() {
        Ok(process_ids) => Ok(find_carriers_among(process_ids, nonces, read_carried_nonce)),
        Err(error) if error.kind() == io::ErrorKind::Unsupported => Ok(HashMap::new()),
        Err(error) => Err(error),
    }
}

/// The environment entry that carries `nonce`, `NAME=nonce`.
pub fn carried_nonce_entry(nonce: &str) -> String {
    format!("{SPAWN_NONCE_ENVIRONMENT_NAME}={nonce}")
}

/// Rechecks the nonce after pinning so a reused process id never authorizes a kill.
pub fn pin_carrier(process_id: u32, nonce: &str) -> io::Result<Option<PinnedProcess>> {
    let Some(process) = pin_running_process(process_id)? else {
        return Ok(None);
    };
    Ok((read_carried_nonce(process_id)?.as_deref() == Some(nonce)).then_some(process))
}

fn read_carried_nonce(process_id: u32) -> io::Result<Option<String>> {
    let prefix = carried_nonce_entry("");
    Ok(read_process_start(process_id)?.and_then(|start| {
        start
            .environment
            .into_iter()
            .find_map(|entry| entry.strip_prefix(&prefix).map(str::to_owned))
    }))
}

// Which of `nonces` each of `process_ids` carries, as `read` reads it, skipping a process whose
// read fails, as one that exits mid-read does.
fn find_carriers_among(
    process_ids: impl IntoIterator<Item = u32>,
    nonces: &HashSet<&str>,
    read: impl Fn(u32) -> io::Result<Option<String>>,
) -> HashMap<u32, String> {
    let mut carriers = HashMap::new();
    for process_id in process_ids {
        match read(process_id) {
            Ok(Some(nonce)) if nonces.contains(nonce.as_str()) => {
                carriers.insert(process_id, nonce);
            }
            Ok(_) => {}
            Err(error) => tracing::warn!(
                process_id,
                error = &error as &(dyn std::error::Error + 'static),
                "A process's environment could not be read, so it was skipped in the nonce \
                 search."
            ),
        }
    }
    carriers
}

#[cfg(test)]
mod tests {
    use std::collections::{HashMap, HashSet};
    use std::io;

    use super::find_carriers_among;

    // Fails when one process's failed read ends the search, as a process exiting between the
    // listing and its read would, so the carriers after it go unfound.
    #[test]
    fn a_process_whose_read_fails_is_skipped_and_the_search_goes_on() {
        let nonces = HashSet::from(["own"]);
        let read = |process_id: u32| match process_id {
            1 => Err(io::Error::other("the process exited mid-read")),
            2 => Ok(Some("another".to_owned())),
            3 => Ok(Some("own".to_owned())),
            _ => Ok(None),
        };

        let carriers = find_carriers_among([1, 2, 3, 4], &nonces, read);

        assert_eq!(carriers, HashMap::from([(3, "own".to_owned())]));
    }
}
