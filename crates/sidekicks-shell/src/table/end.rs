//! Ending shells: a pane's close of one shell, a session's deletion of all of them, and the close
//! of what the shells run in a folder about to be moved or deleted. Each ends the shell's
//! subscriptions and releases the holds they carried before the shell leaves its session, then has
//! the terminal let it go and forgets its child in the orphan registry.

use std::collections::HashSet;
use std::sync::{Arc, Weak};

use futures::FutureExt as _;
use futures::future::{BoxFuture, Shared, join_all};
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::terminal::TerminalCloseRequest;
use sidekicks_contracts::trust_statement::DeviceId;
use sidekicks_ipc::registry::HandlerError;
use sidekicks_provider::driver::child_records::DaemonChildRecords as _;
use sidekicks_std::mutex_lock::lock;
use sidekicks_std::settle_all::{SettleFailures, settle_all};
use sidekicks_terminal::{TerminalError, TerminalHandle, Terminals};

use crate::integration::injection::ShellMarkNonce;
use crate::orphan::guard::OrphanGuard;
use crate::output::stream::ShellOutputEnd;
use crate::record::ShellRecord;
use crate::refusals::terminal_not_found;
use crate::table::open::discard_unread_nonce;
use crate::table::{ShellTable, TableShared};

pub(crate) mod distribution;
mod folder;

type CloseResult = Result<(), Arc<TerminalError>>;
type CloseFailures = SettleFailures<Arc<TerminalError>>;

#[derive(Clone, Copy)]
enum CloseReason {
    Pane,
    Session,
    Folder,
    ProgramEnded(ShellOutputEnd),
}

/// A terminal stays reachable until its close succeeds, even after its tab disappears.
#[derive(Clone)]
pub(crate) struct ClosingShell {
    handle: Option<TerminalHandle>,
    spawn_nonce: Option<String>,
    completion: Shared<BoxFuture<'static, CloseResult>>,
}

/// Holds a deleted session's opens refused until it drops.
pub struct SessionShellsClosed {
    table: Weak<TableShared>,
    session_id: SessionId,
}

impl ShellTable {
    /// Ends a shell and removes it, ending its subscriptions and releasing the holds they
    /// carried; refused `terminal.control.heldByOther` while a run holds it, even with `force`,
    /// and while another device holds it unless `force`. Refuses a session this daemon does not
    /// hold `session.notFound` and a shell the session does not have `terminal.notFound`, so of
    /// two closes of one shell the second is refused. Answers once the terminal has let the
    /// shell go, and fails as a fault when its program outlives its kill.
    pub async fn close(
        &self,
        request: &TerminalCloseRequest,
        device_id: &DeviceId,
    ) -> Result<(), HandlerError> {
        let shell = self
            .shared
            .requested_shell(&request.session_id, &request.terminal_id)
            .await?;
        let ending = shell
            .lease
            .admit_close(device_id, request.force == Some(true), || {
                self.shared
                    .begin_close(&shell, CloseReason::Pane)
                    .map(|closing| {
                        self.shared
                            .start_closes(vec![(Arc::clone(&shell), closing)], "closing a shell")
                    })
            })
            .await?;
        // Another close may have removed the shell while this one waited on its lease.
        let ending = ending.ok_or_else(|| terminal_not_found(&request.terminal_id))?;
        ending
            .await
            .map_err(|error| HandlerError::Internal(Box::new(error)))
    }

    /// Ends every shell of a session being deleted, whoever holds it and those still opening, so
    /// none keeps running in a folder about to go, and refuses the session's opens
    /// `session.notFound` until the answered hold drops. Reports any failures once every close
    /// settles, releasing the hold on failure.
    pub async fn close_session_shells(
        &self,
        session_id: &SessionId,
    ) -> Result<SessionShellsClosed, HandlerError> {
        let opening = {
            let mut sessions = self.shared.lock_sessions();
            let session = self.shared.session_of(&mut sessions, session_id);
            session.close_holds += 1;
            session.list.note_activity();
            session.close_begun.send_replace(());
            session.opening.values().cloned().collect::<Vec<_>>()
        };
        let hold = SessionShellsClosed {
            table: Arc::downgrade(&self.shared),
            session_id: *session_id,
        };
        // An open under way sees the hold once its shell started and leaves the shell here.
        for mut waiting in opening {
            while waiting.changed().await.is_ok() {}
        }
        let shells: Vec<Arc<ShellRecord>> = self
            .shared
            .lock_sessions()
            .get(session_id)
            .map_or_default(|session| session.shells.values().cloned().collect());
        self.shared
            .end_shells(
                &shells,
                CloseReason::Session,
                "closing a deleted session's shells",
            )
            .await
            .map_err(|error| HandlerError::Internal(Box::new(error)))?;
        Ok(hold)
    }
}

impl TableShared {
    async fn end_shells(
        self: &Arc<Self>,
        shells: &[Arc<ShellRecord>],
        reason: CloseReason,
        operation: &'static str,
    ) -> Result<(), CloseFailures> {
        let closings: Vec<_> = shells
            .iter()
            .filter_map(|shell| {
                let closing = self.begin_close(shell, reason)?;
                Some((Arc::clone(shell), closing))
            })
            .collect();
        if closings.is_empty() {
            return Ok(());
        }
        self.start_closes(closings, operation).await
    }

    /// Releases an exited shell's terminal, keeping its tab until a close removes it.
    pub(super) async fn finish_shell(
        self: &Arc<Self>,
        shell: &Arc<ShellRecord>,
        end: ShellOutputEnd,
    ) -> Result<(), CloseFailures> {
        let Some(closing) = self.begin_close(shell, CloseReason::ProgramEnded(end)) else {
            return Ok(());
        };
        self.refresh_list(&shell.session_id);
        self.start_closes(vec![(Arc::clone(shell), closing)], "releasing a terminal")
            .await
    }

    // Install the completion under the same lock that hides the tab. A second pane close
    // is refused, while a session or folder close can join or retry the first one.
    fn begin_close(&self, shell: &Arc<ShellRecord>, reason: CloseReason) -> Option<ClosingShell> {
        let mut sessions = self.lock_sessions();
        let mut closing = lock(&shell.closing);
        let end = match reason {
            CloseReason::Pane | CloseReason::ProgramEnded(_) if shell.is_removed() => return None,
            CloseReason::ProgramEnded(end) => end,
            // A folder move waits for a natural exit without removing its scrollback.
            CloseReason::Folder if shell.handle().is_none() => {
                closing.as_ref()?;
                *shell.progress.borrow()
            }
            CloseReason::Pane | CloseReason::Session | CloseReason::Folder => {
                ShellOutputEnd::Closed
            }
        };
        let remove = end == ShellOutputEnd::Closed;
        if remove {
            let session = sessions.get_mut(&shell.session_id)?;
            if !session
                .shells
                .get(&shell.terminal_id)
                .is_some_and(|held| Arc::ptr_eq(held, shell))
            {
                return None;
            }
            if !shell.is_removed() {
                session.order.retain(|id| *id != shell.terminal_id);
                session.list.mark_changed();
            }
        }
        let (mut handle, mark_nonce, mut spawn_nonce) = self.record_shell_end(shell, end, remove);
        if let Some(previous) = closing.as_ref() {
            if !matches!(previous.completion.peek(), Some(Err(_))) {
                return Some(previous.clone());
            }
            handle = previous.handle;
            spawn_nonce.clone_from(&previous.spawn_nonce);
        }
        let terminals = Arc::clone(&self.deps.terminals);
        let orphan_guard = Arc::clone(&self.deps.orphan_guard);
        let nonce = spawn_nonce.clone();
        let completion = async move {
            let_shell_go(
                &orphan_guard,
                close_terminal(&terminals, handle),
                mark_nonce,
                nonce,
            )
            .await
            .map_err(Arc::new)
        }
        .boxed()
        .shared();
        let started = ClosingShell {
            handle,
            spawn_nonce,
            completion,
        };
        *closing = Some(started.clone());
        drop(closing);
        drop(sessions);
        self.release_streams(shell);
        Some(started)
    }

    // An admitted close owns the terminal and its nonces even if the caller stops waiting.
    fn start_closes(
        self: &Arc<Self>,
        closings: Vec<(Arc<ShellRecord>, ClosingShell)>,
        operation: &'static str,
    ) -> impl Future<Output = Result<(), CloseFailures>> + use<> {
        let table = Arc::clone(self);
        let task = self.deps.runtime.spawn(async move {
            let mut nonces = HashSet::new();
            let ended = join_all(closings.into_iter().map(|(shell, closing)| async move {
                (shell, closing.spawn_nonce, closing.completion.await)
            }))
            .await;
            let mut results = Vec::with_capacity(ended.len());
            for (shell, nonce, result) in ended {
                if result.is_ok() {
                    nonces.extend(nonce);
                    let mut sessions = table.lock_sessions();
                    *lock(&shell.closing) = None;
                    if shell.is_removed()
                        && let Some(session) = sessions.get_mut(&shell.session_id)
                    {
                        session.shells.remove(&shell.terminal_id);
                    }
                    drop(sessions);
                    table.forget_if_idle(&shell.session_id);
                }
                results.push(result);
            }
            table.forget_uncarried_nonces(nonces).await;
            settle_all(results, operation).map(drop)
        });
        async move {
            task.await
                .map_err(|error| SettleFailures::One(Arc::new(TerminalError::Close(error))))?
        }
    }

    fn allow_opens(&self, session_id: &SessionId) {
        if let Some(session) = self.lock_sessions().get_mut(session_id) {
            session.close_holds -= 1;
            session.list.note_activity();
        }
        self.forget_if_idle(session_id);
    }
}

impl Drop for SessionShellsClosed {
    fn drop(&mut self) {
        if let Some(table) = self.table.upgrade() {
            table.allow_opens(&self.session_id);
        }
    }
}

async fn close_terminal(
    terminals: &Terminals,
    handle: Option<TerminalHandle>,
) -> Result<(), TerminalError> {
    match handle {
        Some(handle) => terminals.close(handle).await.map(|_| ()),
        None => Ok(()),
    }
}

/// Waits for an ended shell's terminal to be let go through `closing`, removes its nonce file, and
/// forgets its child in the orphan registry only once the terminal let it go, so a child that
/// outlived its kill stays for the next start's sweep. Fails as the close does.
async fn let_shell_go(
    orphan_guard: &OrphanGuard,
    closing: impl Future<Output = Result<(), TerminalError>>,
    mark_nonce: Option<ShellMarkNonce>,
    spawn_nonce: Option<String>,
) -> Result<(), TerminalError> {
    let closed = closing.await;
    if let Some(mark_nonce) = mark_nonce {
        discard_unread_nonce(&mark_nonce).await;
    }
    if closed.is_ok()
        && let Some(spawn_nonce) = spawn_nonce
    {
        orphan_guard.retire(&spawn_nonce).await;
    }
    closed
}

#[cfg(test)]
mod tests {
    use sidekicks_provider::driver::child_records::DaemonChildRecords as _;
    use sidekicks_terminal::TerminalError;

    use super::let_shell_go;
    use crate::orphan::guard::open_orphan_guard;
    use crate::orphan::registry::OrphanRegistry;

    // Fails when the child's nonce is retired before the terminal is let go, so a child that
    // outlived a failed close is lost to the next start's sweep.
    #[tokio::test]
    async fn a_shell_s_child_leaves_the_registry_only_once_its_terminal_is_let_go() {
        let folder = tempfile::tempdir().expect("a scratch folder");
        let guard = open_orphan_guard(folder.path())
            .await
            .expect("the guard opens");
        let failed = guard.prepare_spawn().await.expect("an intent is recorded");
        let closed = guard.prepare_spawn().await.expect("an intent is recorded");

        let failure = let_shell_go(
            &guard,
            async { Err(TerminalError::Draining) },
            None,
            Some(failed.clone()),
        )
        .await;
        let_shell_go(&guard, async { Ok(()) }, None, Some(closed.clone()))
            .await
            .expect("the close succeeds");

        assert!(failure.is_err(), "the close's failure is answered");
        let kept: Vec<String> = OrphanRegistry::new(folder.path())
            .read_leftover()
            .await
            .expect("the registry reads")
            .entries
            .into_iter()
            .map(|entry| entry.nonce)
            .collect();
        assert_eq!(kept, vec![failed]);
    }
}
