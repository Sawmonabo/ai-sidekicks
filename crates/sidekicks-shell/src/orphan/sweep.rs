//! The start's sweep over what a previous run of the daemon left: first the shells' own holds the
//! system keeps (this instance's shell cgroups on Linux), then the orphan registry, where a child
//! running from that run is killed with its group and everything under it, and every other entry
//! that can be settled is discarded. A kill needs proof the process is the recorded child, pinned by
//! its boot, id and start, or that it carries the child's nonce, read again after pinning.
//! Failed entries remain for the next sweep without preventing startup.

use std::collections::{HashMap, HashSet};
use std::io;
use std::time::Duration;

use sidekicks_platforms::{PinnedProcess, UnendedProcess, end_leftover_shell_containments};
use sidekicks_provider::driver::child_records::nonce_search::{
    carried_nonce_entry, find_processes_carrying_nonces, pin_carrier,
};
use tokio::task::JoinError;

use crate::orphan::registry::{OrphanRegistryEntry, OrphanRegistryLeftover};

/// What the sweep did, counted in registry entries, and what it could not end.
#[derive(Debug, Default)]
pub struct OrphanSweepResult {
    /// Entries whose child or a carrier of its nonce was still running and was killed.
    pub killed: usize,
    /// Entries discarded with nothing signaled.
    pub discarded: usize,
    /// Why the registry file could not be trusted, when it could not; then nothing was signaled.
    pub unreadable_cause: Option<String>,
    /// Why detached children could not be searched for, leaving their entries for another sweep.
    pub listing_error: Option<io::Error>,
    /// The processes that could not be read or killed, each skipped, so it may still run.
    pub skipped: Vec<UnendedProcess>,
}

/// The sweep's blocking task ended before it finished.
#[derive(Debug, thiserror::Error)]
#[error("the orphan sweep ended before it finished")]
pub struct OrphanSweepInterrupted(#[source] JoinError);

/// Ends the shells' holds a previous run left, kills each child it left running in the boot
/// `boot_id` and returns unsettled entries for the next sweep. Fails if the task ends early.
pub(crate) async fn sweep_orphans(
    leftover: OrphanRegistryLeftover,
    boot_id: String,
) -> Result<(OrphanSweepResult, Vec<OrphanRegistryEntry>), OrphanSweepInterrupted> {
    tokio::task::spawn_blocking(move || sweep(leftover, &boot_id))
        .await
        .map_err(OrphanSweepInterrupted)
}

impl OrphanSweepResult {
    /// Writes what the sweep did to the service log.
    pub(crate) fn log(&self) {
        if let Some(error) = &self.listing_error {
            tracing::warn!(
                error = error as &(dyn std::error::Error + 'static),
                "The nonce search failed. This boot's entries were kept for the next sweep."
            );
        }
        for process in &self.skipped {
            tracing::warn!(
                error = process as &(dyn std::error::Error + 'static),
                "A child a previous run of the daemon left could not be read or killed, so it was \
                 skipped."
            );
        }
        match &self.unreadable_cause {
            None => tracing::info!(
                killed = self.killed,
                discarded = self.discarded,
                "The children a previous run of the daemon left were swept."
            ),
            Some(cause) => tracing::warn!(
                killed = self.killed,
                discarded = self.discarded,
                "The orphan registry was discarded unread because {cause}."
            ),
        }
    }
}

fn sweep(
    leftover: OrphanRegistryLeftover,
    boot_id: &str,
) -> (OrphanSweepResult, Vec<OrphanRegistryEntry>) {
    end_leftover_shell_containments();
    let total = leftover.entries.len();
    // A reboot ended every process of the earlier boot, and a process now holding a recorded id is
    // a stranger, so only this boot's entries are looked at.
    let entries: Vec<_> = leftover
        .entries
        .into_iter()
        .filter(|entry| entry.boot_id == boot_id)
        .collect();
    let nonces: HashSet<&str> = entries.iter().map(|entry| entry.nonce.as_str()).collect();
    let (carriers, listing_error) = match find_processes_carrying_nonces(&nonces) {
        Ok(carriers) => (carriers, None),
        Err(error) => (HashMap::new(), Some(error)),
    };
    let mut killed = 0;
    let mut discarded = total - entries.len();
    let mut skipped = Vec::new();
    let mut retained = Vec::new();
    for entry in entries {
        let skipped_before = skipped.len();
        let mut is_killed = false;
        if let Some(record) = &entry.child {
            let ended = match record.pin() {
                Ok(Some(child)) => kill(&child),
                // What the child started may still run in the group it led.
                Ok(None) => record
                    .end_survivors(&carried_nonce_entry(&entry.nonce))
                    .map(|end| {
                        skipped.extend(end.unended);
                        end.is_any_ended
                    }),
                Err(error) => Err(error),
            };
            is_killed = ended.unwrap_or_else(|error| skip(&mut skipped, record.id(), error));
        }
        for (process_id, nonce) in &carriers {
            if *nonce != entry.nonce {
                continue;
            }
            let ended = pin_carrier(*process_id, &entry.nonce)
                .and_then(|process| process.as_ref().map_or(Ok(false), kill));
            is_killed |= ended.unwrap_or_else(|error| skip(&mut skipped, *process_id, error));
        }
        killed += usize::from(is_killed);
        if listing_error.is_some() || skipped.len() > skipped_before {
            retained.push(entry);
        } else {
            discarded += usize::from(!is_killed);
        }
    }
    (
        OrphanSweepResult {
            killed,
            discarded,
            unreadable_cause: leftover.unreadable_cause,
            listing_error,
            skipped,
        },
        retained,
    )
}

// Kills the process with its group and what it started at once; `true` once it is killed.
fn kill(process: &PinnedProcess) -> io::Result<bool> {
    process.stop(Duration::ZERO)?;
    Ok(true)
}

// Adds process `process_id`, which could not be read or killed for `error`, to `skipped`; answers
// that nothing was killed.
fn skip(skipped: &mut Vec<UnendedProcess>, process_id: u32, error: io::Error) -> bool {
    skipped.push(UnendedProcess { process_id, error });
    false
}

#[cfg(test)]
mod tests {
    use std::process::Stdio;

    use sidekicks_platforms::{
        ProcessRecord, pin_child_process, process_identity, wrap_group_child_command,
    };
    use tokio::process::Command;

    use super::{OrphanSweepResult, sweep_orphans};
    use crate::orphan::registry::{OrphanRegistryEntry, OrphanRegistryLeftover};

    /// A child that waits, leading a process group of its own so its kill reaches nothing else.
    const WAITING_CHILD_STAND_IN: &str = "orphan::sweep::tests::a_child_that_waits";

    #[test]
    #[ignore = "run only as the sweep test's child"]
    fn a_child_that_waits() {
        std::thread::sleep(std::time::Duration::from_secs(60));
    }

    fn entry(boot_id: &str, child: ProcessRecord) -> OrphanRegistryLeftover {
        OrphanRegistryLeftover {
            entries: vec![OrphanRegistryEntry {
                nonce: "0123".to_owned(),
                boot_id: boot_id.to_owned(),
                child: Some(child),
            }],
            unreadable_cause: None,
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn only_this_boot_s_child_with_its_own_start_is_killed() {
        let mut command = Command::new(std::env::current_exe().expect("the test program is known"));
        command
            .args(["--exact", WAITING_CHILD_STAND_IN, "--include-ignored"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        let mut child = wrap_group_child_command(command, std::process::id())
            .spawn()
            .expect("the child starts");
        let child_id = child.id().expect("the child has an id");
        let record = pin_child_process(child_id)
            .and_then(|pinned| pinned.record())
            .expect("the child's record is read")
            .expect("the child runs");
        let boot_id = process_identity(std::process::id())
            .expect("this process's identity is read")
            .expect("this process runs")
            .boot_id
            .as_str()
            .to_owned();

        let (other_boot, _) = sweep_orphans(entry("another boot", record.clone()), boot_id.clone())
            .await
            .expect("the sweep runs");
        let mut other_start = serde_json::to_value(&record).expect("the record serializes");
        other_start["start"] = serde_json::json!(record_start(&other_start) + 1);
        let other_start: ProcessRecord =
            serde_json::from_value(other_start).expect("the changed record reads");
        let (stranger, _) = sweep_orphans(entry(&boot_id, other_start), boot_id.clone())
            .await
            .expect("the sweep runs");
        let is_running_after_both = child.try_wait().expect("the child is read").is_none();
        let (own, _) = sweep_orphans(entry(&boot_id, record), boot_id)
            .await
            .expect("the sweep runs");
        let ended = child.wait().await.expect("the child is reaped");

        let discarded = |result: &OrphanSweepResult| {
            (
                result.killed,
                result.discarded,
                result.unreadable_cause.is_none(),
                result.skipped.len(),
            )
        };
        assert_eq!(discarded(&other_boot), (0, 1, true, 0));
        assert_eq!(discarded(&stranger), (0, 1, true, 0));
        assert!(
            is_running_after_both,
            "a discarded entry signaled its process"
        );
        assert_eq!(own.killed, 1);
        assert!(!ended.success());
    }

    fn record_start(record: &serde_json::Value) -> u64 {
        record["start"]
            .as_u64()
            .expect("the record names its start")
    }
}
