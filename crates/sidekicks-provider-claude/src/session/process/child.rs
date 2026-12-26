//! A recorded Claude Code process keeps its launch files until its exit. Private
//! reads also keep their folder until every process in the group or job is stopped.

use std::error::Error;
use std::io;
use std::time::Duration;

use process_wrap::tokio::ChildWrapper;
use sidekicks_platforms::{ChildEnd, ChildExit, ChildTree, read_child_exit};
use sidekicks_provider::child_ending::ChildEnding;
use sidekicks_provider::driver::child_records::ChildRecord;
use tokio::sync::watch;

use crate::spawn::settings::private_file::ClaudePrivateFile;

/// How long a process asked to stop has before it is killed.
const CLAUDE_STOP_KILL_GRACE: Duration = Duration::from_secs(5);

/// Wait for the native child and retire its record only on confirmed cleanup.
/// A failed reap or tree end leaves the record and any private folder intact.
pub(super) async fn own_child(
    child: Box<dyn ChildWrapper>,
    record: ChildRecord,
    private_files: Vec<ClaudePrivateFile>,
    ends: watch::Receiver<Option<ChildEnd>>,
) -> io::Result<ChildExit> {
    let exit = if record.holds_read_folder() {
        wait_for_probe(ChildTree::from_process(child), ends).await
    } else {
        wait_for_leader(child, ends).await
    };
    drop(private_files);
    if exit.is_ok() {
        record.retire().await;
    }
    exit
}

// Even on a natural exit, a stdio server can still hold the folder or the
// process's pipes. End the tree while the leader still owns its group ID.
async fn wait_for_probe(
    mut tree: ChildTree,
    mut ends: watch::Receiver<Option<ChildEnd>>,
) -> io::Result<ChildExit> {
    let mut asked = None;
    let grace = tokio::time::sleep(CLAUDE_STOP_KILL_GRACE);
    tokio::pin!(grace);
    loop {
        let end = tokio::select! {
            biased;
            exited = tree.wait_for_exit() => {
                if let Err(error) = exited {
                    tracing::warn!(%error, "could not wait for Claude Code, ending its tree");
                    asked = Some(ChildEnd::Kill);
                }
                break;
            }
            () = &mut grace, if asked.is_some() => ChildEnd::Kill,
            changed = ends.changed() => changed.ok()
                .and_then(|()| *ends.borrow_and_update())
                .unwrap_or(ChildEnd::Kill),
        };
        asked = Some(end);
        if end == ChildEnd::Kill {
            break;
        }
        grace
            .as_mut()
            .reset(tokio::time::Instant::now() + CLAUDE_STOP_KILL_GRACE);
        if let Err(error) = tree.ask_tree_to_stop().await {
            tracing::warn!(%error, "the Claude Code probe tree could not be asked to stop");
        }
    }
    let status = tree.end_tree_with_status().await?;
    Ok(read_child_exit(&status, asked))
}

// Ordinary sessions can leave their own processes running.
async fn wait_for_leader(
    mut child: Box<dyn ChildWrapper>,
    mut ends: watch::Receiver<Option<ChildEnd>>,
) -> io::Result<ChildExit> {
    let mut ending = ChildEnding::new(CLAUDE_STOP_KILL_GRACE);
    let mut is_handle_held = true;
    let status = loop {
        let end = tokio::select! {
            biased;
            status = child.wait() => break status,
            () = ending.kill_due() => ChildEnd::Kill,
            changed = ends.changed(), if is_handle_held => {
                if changed.is_ok() {
                    let Some(end) = *ends.borrow_and_update() else {
                        continue;
                    };
                    end
                } else {
                    is_handle_held = false;
                    ChildEnd::Kill
                }
            }
        };
        if let Err(error) = ending.ask(&mut *child, end) {
            tracing::warn!(
                error = &error as &(dyn Error + 'static),
                "the Claude Code process could not be asked to end"
            );
        }
    };
    status.map(|status| read_child_exit(&status, ending.asked()))
}
