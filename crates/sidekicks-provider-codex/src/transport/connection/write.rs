//! Delivery on one serialized WebSocket writer. A queued message may reach the
//! service even when its flush fails, times out or loses the waiting caller.

use std::future::{pending, poll_fn};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::task::Poll;
use std::time::Duration;

use serde::Serialize;
use serde_json::value::RawValue;
use sidekicks_contracts::jsonrpc::message::JsonRpcId;
use sidekicks_contracts::run::id::RunId;
use sidekicks_provider::driver::contract::account::WindowTurnReceipt;
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::port::agent_hook::HookDispatch;
use tokio::sync::MutexGuard;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use super::{
    CODEX_REQUEST_TIMEOUT, CodexAnswerHook, CodexAppServerConnection, ConnectionShared,
    ServiceMessageWriter,
};
use crate::app_server_protocol::{THREAD_DELETE_METHOD, ThreadDeleteParams};
use crate::privacy::LaunchSettings;
use crate::service::process::LaunchFolders;
use crate::service::registry::PurgeSelection;
use crate::service::registry::account_home_read::HeldServiceOnHome;
use crate::service::supervisor::CodexService;
use crate::service::supervisor::running_turns::CodexTurnLease;
use crate::session::errors::{CodexError, CodexUnansweredCause};

// Synchronous admission for a request on a service whose login can change in place.
type HoldPayer<'a> = &'a (dyn Fn() -> Result<CodexTurnLease, CodexError> + Sync);

/// Check withdrawal and the selected directories until the socket queues the request.
#[derive(Clone, Copy)]
pub(super) enum Dispatch<'a> {
    Run(RunId, &'a CancellationToken, &'a super::TurnChecks),
    Guarded {
        guards: &'a [&'a CancellationToken],
        selection: Option<Selection<'a>>,
        on_queued: Option<&'a (dyn Fn() + Sync)>,
    },
}

/// Keep the original selection through any wait on the writer or socket.
#[derive(Clone, Copy)]
pub(super) enum Selection<'a> {
    Check(&'a (dyn Fn() -> Result<(), CodexError> + Sync)),
    Folders(&'a LaunchFolders),
    Plugins(
        &'a CodexService,
        &'a CodexAppServerConnection,
        &'a LaunchSettings,
    ),
    Pass {
        folders: Option<&'a LaunchFolders>,
        deadline: Instant,
        payer: Option<HoldPayer<'a>>,
        hook: Option<&'a HookDispatch>,
        window: Option<&'a WindowTurnReceipt>,
    },
    Home(&'a HeldServiceOnHome),
    Purge(&'a PurgeSelection, &'a CodexAppServerConnection),
}

/// An outbound frame's reservation, completed under the same lock as the write.
#[derive(Clone, Copy)]
pub(super) enum Outgoing<'a> {
    Notification,
    Request {
        id: u64,
        dispatch: Option<Dispatch<'a>>,
    },
    Held(&'a str),
    Automatic(&'a JsonRpcId, Option<&'a LaunchFolders>),
}

struct Delivery<'a> {
    connection: &'a ConnectionShared,
    queued: AtomicBool,
    writer: MutexGuard<'a, Option<Box<dyn ServiceMessageWriter>>>,
}

impl<'a> Dispatch<'a> {
    /// Keep the original directory selection even when there are no cancellation tokens.
    pub(super) fn guard_folders(
        guards: &'a [&'a CancellationToken],
        folders: &'a LaunchFolders,
    ) -> Self {
        Self::Guarded {
            guards,
            selection: Some(Selection::Folders(folders)),
            on_queued: None,
        }
    }
}

impl Selection<'_> {
    async fn verify(self) -> Result<(), CodexError> {
        let (folders, hook) = match self {
            Self::Plugins(service, connection, settings) => {
                settings.verify(service).await?;
                service.check_login_settings()?;
                return service.check_personal_connection(connection);
            }
            Self::Check(verify) => return verify(),
            Self::Folders(folders) => (Some(folders), None),
            Self::Pass { folders, hook, .. } => (folders, hook),
            Self::Home(held) => return held.verify().await,
            Self::Purge(selection, connection) => return selection.verify(connection).await,
        };
        if let Some(folders) = folders {
            folders
                .verify()
                .await
                .map_err(|error| CodexError::Driver(DriverError::Internal(Box::new(error))))?;
        }
        // Check the original lead and proxy after every wait for the folders.
        // The proxy can lock the primary connection, so do this before locking
        // the detached connection's state to poll the socket.
        if let Some(hook) = hook {
            hook.verify().await.map_err(CodexError::Driver)?;
        }
        Ok(())
    }
}

impl Drop for Delivery<'_> {
    fn drop(&mut self) {
        // A later flush could deliver the previous message. Retire the socket
        // and its held questions before any other writer can use it.
        if self.queued.load(Ordering::Relaxed) {
            self.writer.take();
            self.connection
                .handle_socket_closed("The Codex connection closed during delivery of a message.");
        }
    }
}

/// A sequence of requests that must keep the same permission to use the writer.
#[derive(Clone, Copy)]
pub(crate) struct CodexRequests<'a> {
    connection: &'a CodexAppServerConnection,
    dispatch: Option<Dispatch<'a>>,
}

impl<'a> From<&'a CodexAppServerConnection> for CodexRequests<'a> {
    fn from(connection: &'a CodexAppServerConnection) -> Self {
        Self {
            connection,
            dispatch: None,
        }
    }
}

impl<'a> From<&'a Arc<CodexAppServerConnection>> for CodexRequests<'a> {
    fn from(connection: &'a Arc<CodexAppServerConnection>) -> Self {
        connection.as_ref().into()
    }
}

impl<'a> CodexRequests<'a> {
    /// Keep a synchronous authorization check through each socket queue attempt.
    pub(crate) fn checked(
        connection: &'a CodexAppServerConnection,
        verify: &'a (dyn Fn() -> Result<(), CodexError> + Sync),
    ) -> Self {
        Self {
            connection,
            dispatch: Some(Dispatch::Guarded {
                guards: &[],
                selection: Some(Selection::Check(verify)),
                on_queued: None,
            }),
        }
    }

    /// Recheck the original source and destination while the writer owns the socket.
    pub(crate) fn for_plugins(
        connection: &'a CodexAppServerConnection,
        service: &'a CodexService,
        settings: &'a LaunchSettings,
        guards: &'a [&'a CancellationToken],
    ) -> Self {
        Self {
            connection,
            dispatch: Some(Dispatch::Guarded {
                guards,
                selection: Some(Selection::Plugins(service, connection, settings)),
                on_queued: None,
            }),
        }
    }

    /// Check the original selection and every guard at each write, including paged reads.
    pub(crate) fn selected(
        connection: &'a CodexAppServerConnection,
        guards: &'a [&'a CancellationToken],
        folders: Option<&'a LaunchFolders>,
        deadline: Instant,
    ) -> Self {
        Self {
            connection,
            dispatch: Some(Dispatch::Guarded {
                guards,
                selection: Some(Selection::Pass {
                    folders,
                    deadline,
                    payer: None,
                    hook: None,
                    window: None,
                }),
                on_queued: None,
            }),
        }
    }

    /// Reject a changed payer immediately before each queue attempt.
    /// Fails if the request does not have a guarded selection.
    pub(crate) fn for_payer(mut self, hold: HoldPayer<'a>) -> Result<Self, CodexError> {
        let Some(Dispatch::Guarded {
            selection: Some(Selection::Pass { payer, .. }),
            ..
        }) = &mut self.dispatch
        else {
            return Err(CodexError::Transport {
                detail: "The Codex request has no payer selection.".to_owned(),
                cause: None,
            });
        };
        *payer = Some(hold);
        Ok(self)
    }

    /// A hook's source conversation can change independently of the selected account.
    /// Refuse a hook turn without its original account selection.
    pub(crate) fn for_hook(mut self, source: &'a HookDispatch) -> Result<Self, CodexError> {
        let Some(Dispatch::Guarded {
            selection:
                Some(Selection::Pass {
                    folders: Some(_),
                    hook,
                    ..
                }),
            ..
        }) = &mut self.dispatch
        else {
            return Err(CodexError::Transport {
                detail: "The hook's Codex account is unavailable.".to_owned(),
                cause: None,
            });
        };
        *hook = Some(source);
        Ok(self)
    }

    /// Check consent until the first successful queue, then record dispatch before
    /// a fallible flush. Reject requests without the payer's original selection.
    pub(crate) fn for_window(
        mut self,
        receipt: &'a WindowTurnReceipt,
        record: &'a (dyn Fn() + Sync),
    ) -> Result<Self, CodexError> {
        let Some(Dispatch::Guarded {
            selection: Some(Selection::Pass { window, .. }),
            ..
        }) = &mut self.dispatch
        else {
            return Err(CodexError::Transport {
                detail: "The Codex request has no dispatch guard.".to_owned(),
                cause: None,
            });
        };
        *window = Some(receipt);
        self.on_queued(record)
    }

    /// Record the first queue on the writer, before flushing. The callback runs
    /// under the transport lock and must never enter routing. Reject a second
    /// receipt instead of replacing a dispatch guard's existing callback.
    pub(crate) fn on_queued(mut self, record: &'a (dyn Fn() + Sync)) -> Result<Self, CodexError> {
        let dispatch = self.dispatch.get_or_insert(Dispatch::Guarded {
            guards: &[],
            selection: None,
            on_queued: None,
        });
        if let Dispatch::Guarded { on_queued, .. } = dispatch
            && on_queued.is_none()
        {
            *on_queued = Some(record);
            return Ok(self);
        }
        Err(CodexError::Transport {
            detail: "The Codex request already has a dispatch receipt.".to_owned(),
            cause: None,
        })
    }

    /// Wait for the reply once queued, as in [`CodexAppServerConnection::request`].
    pub(crate) async fn request(
        self,
        method: &str,
        params: &(impl Serialize + Sync),
    ) -> Result<Box<RawValue>, CodexError> {
        self.request_within(method, params, CODEX_REQUEST_TIMEOUT)
            .await
    }

    /// Apply an ordered reply to the same selection held through dispatch.
    /// Fails as [`CodexAppServerConnection::request_ordered`] does.
    pub(crate) async fn request_ordered(
        self,
        method: &str,
        params: &(impl Serialize + Sync),
        on_answered: CodexAnswerHook,
    ) -> Result<Box<RawValue>, CodexError> {
        self.connection
            .request_hooked(
                method,
                params,
                CODEX_REQUEST_TIMEOUT,
                Some(on_answered),
                self.dispatch,
            )
            .await
    }

    /// Keep this selection through dispatch and let the transport bound the write and reply.
    /// Fails as [`CodexAppServerConnection::request_within`] does.
    pub(crate) async fn request_within(
        self,
        method: &str,
        params: &(impl Serialize + Sync),
        timeout: Duration,
    ) -> Result<Box<RawValue>, CodexError> {
        self.connection
            .request_hooked(method, params, timeout, None, self.dispatch)
            .await
    }
}

impl CodexAppServerConnection {
    /// Delete through this connection only. A purge must still have its payer's admission
    /// and original directories when the socket can accept the request.
    pub(crate) async fn delete_thread(
        &self,
        params: &ThreadDeleteParams,
        timeout: Duration,
        selected: Option<&PurgeSelection>,
    ) -> Result<(), CodexError> {
        let guards;
        let dispatch = if let Some(check) = selected {
            guards = check.guards();
            Some(Dispatch::Guarded {
                guards: &guards,
                selection: Some(Selection::Purge(check, self)),
                on_queued: None,
            })
        } else {
            None
        };
        self.request_hooked(THREAD_DELETE_METHOD, params, timeout, None, dispatch)
            .await
            .map(drop)
    }
}

impl ConnectionShared {
    /// Sends an answer before the request deadline, checking any held delivery
    /// under the writer lock. Fails if the service or the caller withdrew it.
    pub(super) async fn write_answer(
        &self,
        method: &str,
        text: String,
        reply: Outgoing<'_>,
    ) -> Result<(), CodexError> {
        let deadline = Instant::now() + CODEX_REQUEST_TIMEOUT;
        self.send_text(method, text, reply, deadline, CODEX_REQUEST_TIMEOUT)
            .await
    }

    /// Writes one message. Transport failures before queueing leave an ask
    /// available for another answer. Uncertain delivery is never replayed.
    pub(super) async fn send_text(
        &self,
        method: &str,
        text: String,
        outgoing: Outgoing<'_>,
        deadline: Instant,
        timeout: Duration,
    ) -> Result<(), CodexError> {
        let closed = || CodexError::Transport {
            detail: format!("Cannot send \"{method}\". {}", self.close_reason()),
            cause: None,
        };
        let late = || CodexError::Transport {
            detail: format!("The deadline for sending \"{method}\" passed before it was sent."),
            cause: None,
        };
        let withdrawn = || CodexError::Transport {
            detail: "Codex withdrew the request before the answer was sent.".to_owned(),
            cause: None,
        };
        let lifetime = match outgoing {
            Outgoing::Held(key) => {
                let state = self.lock_state();
                Some(state.held.get(key).ok_or_else(withdrawn)?.withdrawn.clone())
            }
            Outgoing::Notification | Outgoing::Request { .. } | Outgoing::Automatic(..) => None,
        };
        let withdrawal = async {
            match &lifetime {
                Some(token) => token.cancelled().await,
                None => pending().await,
            }
        };
        tokio::pin!(withdrawal);
        let dispatch = match outgoing {
            Outgoing::Request { dispatch, .. } => dispatch,
            Outgoing::Notification | Outgoing::Held(_) | Outgoing::Automatic(..) => None,
        };
        let selection = match (dispatch, outgoing) {
            (Some(Dispatch::Guarded { selection, .. }), _) => selection,
            (Some(Dispatch::Run(_, _, checks)), _) => checks
                .bridge
                .as_deref()
                .map(|check| Selection::Check(check)),
            (_, Outgoing::Automatic(_, folders)) => folders.map(Selection::Folders),
            _ => None,
        };
        // All pages and both starts share the original pass deadline. Once queued,
        // the transport still needs the reply to interrupt an accepted turn.
        let queue_deadline = match selection {
            Some(Selection::Pass {
                deadline: until, ..
            }) => deadline.min(until),
            _ => deadline,
        };
        if Instant::now() >= queue_deadline {
            return Err(late());
        }
        let queue_timeout = tokio::time::sleep_until(queue_deadline);
        tokio::pin!(queue_timeout);
        let abandoned = async {
            match dispatch {
                Some(Dispatch::Run(run_id, stop, checks)) => {
                    if let Some(opening) = &checks.opening {
                        tokio::select! {
                            () = stop.cancelled() => {},
                            () = opening.withdrawn() => {},
                        }
                    } else {
                        stop.cancelled().await;
                    }
                    CodexError::TurnWithdrawn { run_id }
                }
                Some(Dispatch::Guarded { guards: [], .. }) | None => pending().await,
                Some(Dispatch::Guarded { guards, .. }) => {
                    let ended = guards.iter().map(|guard| Box::pin(guard.cancelled()));
                    drop(futures::future::select_all(ended).await);
                    CodexError::Transport {
                        detail: "The request was withdrawn before Codex could start it.".to_owned(),
                        cause: None,
                    }
                }
            }
        };
        tokio::pin!(abandoned);
        let writer = tokio::select! {
            biased;
            () = self.retired.cancelled() => return Err(closed()),
            () = &mut withdrawal => return Err(withdrawn()),
            error = &mut abandoned => return Err(error),
            () = &mut queue_timeout => return Err(late()),
            writer = self.writer.lock() => writer,
        };
        let mut delivery = Delivery {
            connection: self,
            queued: AtomicBool::new(false),
            writer,
        };
        let writer = delivery.writer.as_mut().ok_or_else(closed)?;
        let cause = {
            let mut send = writer.send_text(method, text, &delivery.queued);
            let mut checking = None;
            // A replacement reserves its delivery under this same lock. Check and poll as
            // one operation, never holding the lock while a slow flush is pending.
            let write = poll_fn(|context| {
                // Acquire after any folder wait, before the connection lock the payer check
                // also takes. Drop after the lock, even on Pending. A flush holds no lease.
                let _payer;
                // Check after acquiring the writer and again if the sink could not
                // queue the frame. Never block the reader during a directory lookup.
                if !delivery.queued.load(Ordering::Relaxed)
                    && let Some(selection) = selection
                {
                    if queue_timeout.as_mut().poll(context).is_ready() {
                        return Poll::Ready(Some(Err(late())));
                    }
                    if let Poll::Ready(error) = abandoned.as_mut().poll(context) {
                        return Poll::Ready(Some(Err(error)));
                    }
                    let check = checking.get_or_insert_with(|| Box::pin(selection.verify()));
                    let result = std::task::ready!(check.as_mut().poll(context));
                    checking = None;
                    if let Err(error) = result {
                        return Poll::Ready(Some(Err(error)));
                    }
                    if let Selection::Pass {
                        payer: Some(hold), ..
                    } = selection
                    {
                        _payer = match hold() {
                            Ok(lease) => lease,
                            Err(error) => return Poll::Ready(Some(Err(error))),
                        };
                    }
                }
                let mut state = self.lock_state();
                if Instant::now() >= deadline
                    || state.close_reason.is_some()
                    || self.retired.is_cancelled()
                    || matches!(outgoing, Outgoing::Held(key) if !state.held.contains_key(key))
                {
                    return Poll::Ready(None);
                }
                if !delivery.queued.load(Ordering::Relaxed) {
                    if let Poll::Ready(error) = abandoned.as_mut().poll(context) {
                        return Poll::Ready(Some(Err(error)));
                    }
                    if Instant::now() >= queue_deadline {
                        return Poll::Ready(Some(Err(late())));
                    }
                    if let Some(Selection::Pass {
                        window: Some(receipt),
                        ..
                    }) = selection
                        && let Err(error) = receipt.begin_turn()
                    {
                        return Poll::Ready(Some(Err(CodexError::Driver(DriverError::Internal(
                            Box::new(error),
                        )))));
                    }
                }
                let mut poll = || send.as_mut().poll(context);
                let result = if !delivery.queued.load(Ordering::Relaxed)
                    && let Some(Dispatch::Run(run_id, _, checks)) = dispatch
                    && let Some(opening) = &checks.opening
                {
                    let result = opening.submit(|| {
                        let result = poll();
                        let sent = matches!(result, Poll::Ready(Ok(())))
                            || delivery.queued.load(Ordering::Relaxed);
                        (result, sent)
                    });
                    let Some(result) = result else {
                        return Poll::Ready(Some(Err(CodexError::TurnWithdrawn { run_id })));
                    };
                    result
                } else {
                    poll()
                };
                let sent = matches!(result, Poll::Ready(Ok(())));
                let queued = delivery.queued.load(Ordering::Relaxed);
                match outgoing {
                    Outgoing::Request { id, .. } if sent || queued => {
                        let written = state.written + 1;
                        if let Some(request) = state.pending.get_mut(&id)
                            && request.sent_at.is_none()
                        {
                            request.sent_at = Some((written, Instant::now()));
                            state.written = written;
                            if let Some(Dispatch::Guarded {
                                on_queued: Some(record),
                                ..
                            }) = dispatch
                            {
                                record();
                            }
                        }
                    }
                    Outgoing::Automatic(id, _) if sent => {
                        state.automatic.remove(id);
                    }
                    Outgoing::Held(key) if sent => {
                        let completed = state.held.remove(key);
                        drop(state);
                        drop(completed);
                    }
                    Outgoing::Held(key) if queued => {
                        if let Some(ask) = state.held.get_mut(key) {
                            ask.flushing = true;
                        }
                    }
                    Outgoing::Notification
                    | Outgoing::Request { .. }
                    | Outgoing::Held(_)
                    | Outgoing::Automatic(..) => {}
                }
                result.map(Some)
            });
            tokio::select! {
                biased;
                () = self.retired.cancelled() => CodexUnansweredCause::ConnectionClosed {
                    reason: self.close_reason(),
                },
                () = &mut withdrawal => CodexUnansweredCause::ConnectionClosed {
                    reason: "Codex withdrew the request while the answer was being sent."
                        .to_owned(),
                },
                () = tokio::time::sleep_until(deadline) => {
                    CodexUnansweredCause::Deadline { timeout }
                },
                result = write => match result {
                    Some(result) => return result,
                    None if Instant::now() >= deadline => {
                        CodexUnansweredCause::Deadline { timeout }
                    },
                    None => CodexUnansweredCause::ConnectionClosed {
                        reason: "The Codex request is no longer open.".to_owned(),
                    },
                },
            }
        };
        if delivery.queued.load(Ordering::Relaxed) {
            Err(CodexError::Unanswered {
                method: method.to_owned(),
                cause,
            })
        } else if self.retired.is_cancelled() {
            Err(closed())
        } else if lifetime
            .as_ref()
            .is_some_and(CancellationToken::is_cancelled)
        {
            Err(withdrawn())
        } else {
            Err(late())
        }
    }
}
