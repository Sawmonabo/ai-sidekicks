//! Native managed starts keep the socket and child record until the same tree is reaped.

use std::error::Error;
use std::io;
use std::process::Stdio;
use std::sync::Arc;

use sidekicks_contracts::run::control::ProcessExit;
use sidekicks_platforms::{ChildEnd, ChildTree, Spawner, read_child_exit};
use sidekicks_provider::account::read_folder::PrivateSocket;
use sidekicks_provider::child_ending::ChildEnds;
use sidekicks_provider::driver::child_records::{
    ChildRecord, DaemonChildRecords, RecordedChild, UnconfirmedChild, spawn_recorded_child,
};
use tokio::sync::{oneshot, watch};

use super::{
    ChildLaunchFailure, CodexListener, CodexProcessLaunch, ManagedCodexService, UnconfirmedLaunch,
    share_service_exit, wait_with_output_tail,
};

/// Starts a Codex service of the daemon's own that no session runs on, on `spawner`'s thread,
/// prepared as every child of the daemon is and recorded in `child_records` until its reap, its
/// standard input closed and both outputs kept in one tail. Fails with the record's error, the
/// spawn's, or the spawner's when its thread has ended.
pub(in crate::service) async fn start_managed_codex_service(
    spawner: &Spawner,
    child_records: &Arc<dyn DaemonChildRecords>,
    mut launch: CodexProcessLaunch,
    socket: Arc<PrivateSocket>,
) -> Result<ManagedCodexService, ChildLaunchFailure> {
    let settings = launch
        .personal
        .as_mut()
        .and_then(super::PersonalLaunchCheck::take_settings);
    let (mut command, check) = launch.into_command(spawner);
    command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let selected = Arc::clone(&socket);
    let started = spawn_recorded_child(
        spawner,
        child_records,
        command,
        None,
        settings,
        move |_, _| {
            selected.dispatch()?;
            check()
        },
    )
    .await;
    let RecordedChild { child, record } = match started {
        Ok(child) => child,
        Err(error) => {
            let pending = if let Some(child) = UnconfirmedChild::from_error(&error) {
                Some(UnconfirmedLaunch::Unrecorded(child, socket))
            } else {
                socket.confirm_end();
                None
            };
            return Err(ChildLaunchFailure { error, pending });
        }
    };
    // Pin before the owner can reap it. If the pin fails, skip the pin-based exit
    // watch and have that same owner kill and reap the tree immediately.
    let mut child = ChildTree::from_process(child);
    let pinned = child.pin_leader().and_then(|pinned| {
        pinned.ok_or_else(|| io::Error::other("the Codex service has already ended"))
    });
    let (ends, ends_received) = ChildEnds::new();
    let (exit, exit_received) = oneshot::channel();
    if pinned.is_err() {
        ends.ask(ChildEnd::Kill);
    }
    tokio::spawn(own_managed_child(
        child,
        record,
        ends_received,
        exit,
        socket,
    ));
    let exit = share_service_exit(exit_received);
    match pinned {
        Ok(pin) => Ok(ManagedCodexService {
            listener: CodexListener::Native(pin),
            ends: Arc::new(ends),
            exit,
        }),
        Err(error) => Err(ChildLaunchFailure {
            error,
            pending: Some(UnconfirmedLaunch::Native(exit)),
        }),
    }
}

// The leader remains pinned and unreaped until the tree has been ended. Retire
// its record only after both the end and reap succeed.
async fn own_managed_child(
    mut child: ChildTree,
    record: ChildRecord,
    mut ends: watch::Receiver<Option<ChildEnd>>,
    exit: oneshot::Sender<io::Result<ProcessExit>>,
    socket: Arc<PrivateSocket>,
) {
    let output = child
        .take_stdout()
        .expect("the service's standard output is piped");
    let error = child
        .take_stderr()
        .expect("the service's standard error is piped");
    let waiting = async {
        let mut asked_end = (*ends.borrow()).filter(|end| *end == ChildEnd::Kill);
        while asked_end != Some(ChildEnd::Kill) {
            tokio::select! {
                biased;
                ended = child.wait_for_exit() => {
                    ended?;
                    break;
                }
                changed = ends.changed() => {
                    if changed.is_err() || *ends.borrow_and_update() == Some(ChildEnd::Kill) {
                        asked_end = Some(ChildEnd::Kill);
                        break;
                    }
                    if let Err(error) = child.ask_tree_to_stop().await {
                        tracing::warn!(
                            error = &error as &(dyn Error + 'static),
                            "the Codex service could not be asked to stop"
                        );
                    }
                    asked_end = Some(ChildEnd::Stop);
                }
            }
        }
        child.end_tree().await?;
        let status = child.wait().await?;
        socket.confirm_end();
        drop(socket);
        record.retire().await;
        Ok(read_child_exit(&status, asked_end))
    };
    let composed = wait_with_output_tail(waiting, output, error).await;
    if exit.send(composed).is_err() {
        tracing::debug!("the Codex service's handle dropped before its exit");
    }
}
