//! A task's follow across its server's Reconnects and the daemon's restart. A follow on a server
//! at an address that its connection's close cut waits for the connection a Reconnect publishes in
//! its place, and goes on there through `resume_task`, adopting the task's watch with its open and
//! kept questions and its asked keys; a stdio server's task died with its process, so its end
//! stays unknown.
//!
//! - While it waits, the contact reads why no connection of the task's endpoint is live, read
//!   again at each publication: none is (`NotConfigured`), or the live one reaches another address
//!   (`Reconfigured`). While the connection that ended is still the one published, as when its
//!   transport ended on its own, nothing reaches the server, so 300 s after the task's last
//!   answered poll, or after the wait's start when none was answered, the contact reads what a
//!   failed poll then reads: a sign-in not accepted, errors that persisted, or `Lost`. The re-bind
//!   writes back the arm the contact held before.
//! - The wait never times out. The session's close ends it with the end unknown, which the
//!   dispatch writes. A durable stop waits for the server to return. The client's stop writes
//!   nothing so the next restart can pick up the wait. A
//!   wait that ends without a re-bind ends the task's watch, which withdraws its questions.
//! - After a restart, a receipt in flight is resumed through the dispatch's own race. The start
//!   withdrew every question the client had asked, so nothing is withdrawn here: a plain call's
//!   end and a stdio server's task read unknown at once, a 2026-07-28 task asks each input anew,
//!   and a 2025-11-25 task found waiting on input is canceled before anything is held.

use std::sync::{Arc, Mutex};

use sidekicks_contracts::run::id::RunId;
use tokio::sync::watch;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use crate::client::connection::McpServerConnection;
use crate::client::connection::standing::{
    McpConnectionAbsence, McpReplacement, McpStandingConnection,
};
use crate::client::dispatch::{
    CallHandleSink, CallRace, McpDispatchedCall, McpToolDispatch, McpToolDispatchError, race_call,
};
use crate::client::poll::{CONTACT_LOST_AFTER, cause_at_contact_lost};
use crate::client::tasks::{
    McpServerEndpoint, McpTaskContact, McpTaskGeneration, McpTaskResumption, McpToolCallEnd,
    McpToolCallError,
};
use crate::command_receipts::{CommandOutcome, InFlightReceipt};

impl McpToolDispatch {
    /// Resumes `receipt`, which the daemon's restart left in flight, over `standing`, with the
    /// marks and the race of [`Self::call`]: a plain call's end, or a stdio server's task's, reads
    /// unknown at once, nothing sent. A task at an address waits for a live connection of its
    /// endpoint, `contact` reading why none is, and is followed there from a fresh poll; a
    /// 2025-11-25 task its first answered poll reads waiting on input is canceled first, its end
    /// then lost, and a refusal reads `CancelRefused` that no stop asked for. A session stop
    /// reaches the task before any poll. A tool stop follows a refused task to its real end.
    /// Fails with `ClientStopping`, writing nothing, while the client stops.
    pub(crate) async fn resume(
        &self,
        standing: &McpStandingConnection,
        receipt: InFlightReceipt,
        contact: &watch::Sender<McpTaskContact>,
        cancellation: &CancellationToken,
    ) -> Result<McpDispatchedCall, McpToolDispatchError> {
        // Taken before the marks are read, so a close that marks after the read waits for it.
        let _tracked = standing.track();
        if standing.is_stopping() {
            return Err(McpToolDispatchError::ClientStopping);
        }
        // A plain call's server keeps nothing to resume, and a stdio server's task died with its
        // process.
        let Some(task) = receipt.task.filter(|task| task.endpoint.is_address()) else {
            let race = CallRace::Ended(Ok(McpToolCallEnd::ConnectionClosed));
            return self.end_dispatch(standing, receipt.id, race).await;
        };
        let durable_stop = receipt.background.is_some() || receipt.session_stopped;
        let wait = if durable_stop {
            CancellationToken::new()
        } else {
            cancellation.clone()
        };
        if receipt.cancel_requested {
            cancellation.cancel();
        }
        let (run_id, generation) = (receipt.run_id, task.mcp_task_generation);
        let connection = if let Ok(live) = standing.live(&task.endpoint, generation) {
            live
        } else {
            let waited = wait_for_connection(
                standing,
                None,
                None,
                &task.endpoint,
                generation,
                contact,
                &wait,
            );
            match waited.await {
                Ok(joined) => joined,
                Err(race) => return self.end_dispatch(standing, receipt.id, race).await,
            }
        };
        if receipt.session_stopped {
            let mut current = connection;
            let race = loop {
                // A stopped session owes only the cancel and its final read. In particular,
                // do not open a question or start polling before that cancel has gone out.
                let Some(owner) =
                    current.watch_task(generation, run_id, &task.mcp_task_id, contact)
                else {
                    break CallRace::Ended(Err(McpToolCallError::UnexpectedResult));
                };
                owner.stop_asking();
                if let Some(end) =
                    super::end_at_session_close(&current, generation, &task.mcp_task_id).await
                {
                    break CallRace::Ended(Ok(end));
                }
                drop(owner);
                match wait_for_connection(
                    standing,
                    Some(&current),
                    None,
                    &task.endpoint,
                    generation,
                    contact,
                    &wait,
                )
                .await
                {
                    Ok(replacement) => current = replacement,
                    Err(race) => break race,
                }
            };
            return self.end_dispatch(standing, receipt.id, race).await;
        }
        let sink = CallHandleSink {
            claimed: None,
            stop_receipt: durable_stop.then_some((&self.receipts, receipt.id)),
            stop_after_cancel: connection.scope.binding.is_some()
                && connection.scope.changed.is_none(),
            recorder: &self.recorder,
            handle: Mutex::new(Some((generation, task.mcp_task_id.clone()))),
        };
        let following = watch::Sender::new(Arc::clone(&connection));
        let ending = async {
            // Boxed, so the follow's future is held only once a task is resumed.
            let end = Box::pin(connection.resume_task(
                standing,
                run_id,
                generation,
                &task.mcp_task_id,
                McpTaskResumption::AfterRestart,
                contact,
            ))
            .await;
            follow_across_reconnects(
                standing,
                run_id,
                (generation, task.mcp_task_id.clone()),
                end,
                &following,
                contact,
                &wait,
            )
            .await
        };
        // Boxed, so the race, which holds the follow, is kept off the caller's future.
        let race = Box::pin(race_call(
            standing,
            &sink,
            &following,
            ending,
            contact,
            cancellation,
        ))
        .await;
        self.end_dispatch(standing, receipt.id, race).await
    }
}

/// Follows run `run_id`'s task, accepted under the handle's generation and id, on from `end`, the
/// end its follow on `following`'s connection reached: while that end is the close of a
/// connection to a server at an address, it waits for the connection that replaces it, sets
/// `following` to it and resumes the follow there. Comes to the race the last follow's end, or the
/// wait's, gives.
pub(super) async fn follow_across_reconnects(
    standing: &McpStandingConnection,
    run_id: RunId,
    (generation, mcp_task_id): (McpTaskGeneration, String),
    mut end: Result<McpToolCallEnd, McpToolCallError>,
    following: &watch::Sender<Arc<McpServerConnection>>,
    contact: &watch::Sender<McpTaskContact>,
    cancellation: &CancellationToken,
) -> CallRace {
    loop {
        let closed = Arc::clone(&following.borrow());
        if !matches!(end, Ok(McpToolCallEnd::ConnectionClosed))
            || !closed.task_endpoint().is_address()
        {
            return CallRace::Ended(end);
        }
        let replacement = match wait_for_replacement(
            standing,
            &closed,
            run_id,
            generation,
            &mcp_task_id,
            contact,
            cancellation,
        )
        .await
        {
            Ok(replacement) => replacement,
            Err(race) => return race,
        };
        following.send_replace(Arc::clone(&replacement));
        // Boxed, so the resumed follow's future is held only once a task is re-bound.
        end = Box::pin(replacement.resume_task(
            standing,
            run_id,
            generation,
            &mcp_task_id,
            McpTaskResumption::AfterReconnect,
            contact,
        ))
        .await;
    }
}

/// Waits for the connection that replaces `closed` at its endpoint, as [`wait_for_connection`]
/// does. The task `mcp_task_id`'s watch is held meanwhile, so a wait dropped with its dispatch
/// withdraws the task's questions; it is left for the follow on the replacement to adopt, or
/// dropped when the wait ends otherwise.
async fn wait_for_replacement(
    standing: &McpStandingConnection,
    closed: &Arc<McpServerConnection>,
    run_id: RunId,
    generation: McpTaskGeneration,
    mcp_task_id: &str,
    contact: &watch::Sender<McpTaskContact>,
    cancellation: &CancellationToken,
) -> Result<Arc<McpServerConnection>, CallRace> {
    let task_watch = closed
        .watch_task(generation, run_id, mcp_task_id, contact)
        .ok_or(CallRace::Ended(Err(McpToolCallError::UnexpectedResult)))?;
    let replacement = wait_for_connection(
        standing,
        Some(closed),
        task_watch.contact.answered_at(),
        closed.task_endpoint(),
        generation,
        contact,
        cancellation,
    )
    .await;
    let replacement = replacement?;
    if closed.scope.binding != replacement.scope.binding || !task_watch.transfer(&replacement.scope)
    {
        return Err(CallRace::Ended(Err(McpToolCallError::UnexpectedResult)));
    }
    Ok(replacement)
}

/// Waits for a live connection other than `after` that reaches `endpoint`, `contact` reading
/// meanwhile why none is, read again at each publication, the arm the cause it held picks once
/// 300 s pass from `answered_at`, the task's last answered poll, or from the wait's start when no
/// poll was answered, while `after` is still the one published, and, once one is, the arm it held
/// before. A wait that ends otherwise gives the race its end unknown: written by the dispatch at
/// the session's close and by the caller at its cancel, and nothing written at the client's stop.
async fn wait_for_connection(
    standing: &McpStandingConnection,
    after: Option<&Arc<McpServerConnection>>,
    answered_at: Option<Instant>,
    endpoint: &McpServerEndpoint,
    generation: McpTaskGeneration,
    contact: &watch::Sender<McpTaskContact>,
    cancellation: &CancellationToken,
) -> Result<Arc<McpServerConnection>, CallRace> {
    let held = *contact.borrow();
    let lost_at = answered_at.unwrap_or_else(Instant::now) + CONTACT_LOST_AFTER;
    let show_absence = |absence: Option<McpConnectionAbsence>| {
        let arm = match absence {
            Some(McpConnectionAbsence::NotConfigured) => McpTaskContact::NotConfigured,
            Some(McpConnectionAbsence::Reconfigured) => McpTaskContact::Reconfigured,
            // The connection that ended is still published, so nothing reaches the server; the
            // cause the contact held picks the arm, as a follow's own failed poll does.
            None if Instant::now() >= lost_at => cause_at_contact_lost(held),
            None => held,
        };
        contact.send_if_modified(|state| {
            let is_new = *state != arm;
            *state = arm;
            is_new
        });
    };
    let mut is_lost_due = false;
    // The replacement's wait reads the client's stop first, then the session's close, so a stop
    // that also cancels writes nothing. Lost's clock coming due starts the wait again, which reads
    // the absence anew.
    let replaced = loop {
        tokio::select! {
            biased;
            replaced = standing.replacement(after, endpoint, generation, &show_absence) => {
                break Some(replaced);
            }
            () = cancellation.cancelled() => break None,
            () = tokio::time::sleep_until(lost_at), if !is_lost_due => is_lost_due = true,
        }
    };
    match replaced {
        Some(McpReplacement::Replaced(replacement)) => {
            let is_absence_shown = matches!(
                *contact.borrow(),
                McpTaskContact::NotConfigured | McpTaskContact::Reconfigured
            );
            if is_absence_shown {
                contact.send_modify(|state| *state = held);
            }
            Ok(replacement)
        }
        Some(McpReplacement::SessionClosed) => Err(CallRace::Settled(
            Ok(McpToolCallEnd::ConnectionClosed),
            CommandOutcome::Unknown,
        )),
        None => Err(CallRace::Ended(Ok(McpToolCallEnd::ConnectionClosed))),
        Some(McpReplacement::ClientStopping) => Err(CallRace::ClientStopping),
    }
}

#[cfg(test)]
mod tests;
