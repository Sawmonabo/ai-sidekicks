//! One daemon task follows explicit watch and cleanup choices. A pane, a second session and
//! this task all share the request reader, including its retry deadline and invalidations.

use std::collections::HashMap;
use std::error::Error;
use std::sync::Arc;
use std::time::Duration;

use futures::{StreamExt as _, stream};
use sidekicks_contracts::event::registry::SessionEventType;
use sidekicks_contracts::event::session::SessionEvent;
use sidekicks_contracts::git::hosting::{ChangeRequestIdentity, ChangeRequestState, GitHostKind};
use sidekicks_contracts::git::links::RequestWatch;
use sidekicks_contracts::session::controls::events::{SessionNotice, SessionNoticePostedPayload};
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::text::NonEmptyText;
use sidekicks_ipc::registry::HandlerError;
use sidekicks_store::database::connection::read_pool::ReadLength;
use sidekicks_store::database::schema::session_directory::session_exists_statement;
use sidekicks_store::events::session::appender::{SessionEventDraft, SessionEventLinkage};
use sidekicks_store::events::session::followers::SessionEventFollowers;
use sidekicks_store::events::session::ownership::writable_statement;
use sidekicks_workspace::git::actions::Checkout;
use sidekicks_workspace::git::links::watch::Updates;
use sidekicks_workspace::git::links::{self, LinkError, PortableLink};
use sidekicks_workspace::git::process::hosting::HostingError;
use sidekicks_workspace::git::worktree::service::cleanup::merged::held_result;
use tokio::sync::watch;
use tokio::time::{Instant, sleep_until};
use tokio_util::sync::CancellationToken;

use super::requests::{Observation, Reader};
use super::{Actions, read_failure};
use crate::daemon::process::workspace_services::WorktreeCleanupRequests;
use crate::orchestration::session_messages::SessionMessageService;

const PARALLEL_READS: usize = 4;
const LOCAL_RETRY: Duration = Duration::from_secs(10);

struct Worker {
    actions: Arc<Actions>,
    worktrees: WorktreeCleanupRequests,
    messages: Arc<SessionMessageService>,
    stop: CancellationToken,
}

// Keep the shared frame and its rate limit alive across sleeps, even with Review closed.
struct Lease {
    _reader: Arc<Reader>,
    changes: watch::Receiver<u64>,
    refresh_at: Instant,
    record: PortableLink,
}

type Watches = HashMap<(SessionId, ChangeRequestIdentity), Lease>;

/// Recover durable demand at startup. Session reactivation and link changes also wake an idle
/// worker, so a daemon without active watches never has to poll for them.
pub(crate) fn start(
    actions: Arc<Actions>,
    worktrees: WorktreeCleanupRequests,
    messages: Arc<SessionMessageService>,
    stop: CancellationToken,
    followers: &Arc<SessionEventFollowers>,
) {
    super::settlements::start(Arc::clone(&actions), followers, stop.clone());
    let wake = Arc::clone(&actions.watch_wake);
    let events = followers.follow_all(move |event| {
        if matches!(
            event.envelope.event_type(),
            SessionEventType::SessionArchived
                | SessionEventType::SessionReactivated
                | SessionEventType::SessionClosed
        ) {
            wake.notify_one();
        }
        Ok(())
    });
    tokio::spawn(async move {
        let _events = events;
        Worker {
            actions,
            worktrees,
            messages,
            stop,
        }
        .run()
        .await;
    });
}

async fn observe(
    actions: &Actions,
    session: SessionId,
    record: &PortableLink,
    fresh: bool,
) -> Result<Option<Observation>, HandlerError> {
    // Checkout transitions and an unavailable guest are not evidence that the hosting
    // viewer lost access. Leave the grant intact for the worker's next attempt.
    let checkout = Checkout::open(
        actions.git.clone().running_guests_only(),
        Arc::clone(&actions.reads),
        session,
    )
    .await
    .map_err(read_failure)?;
    let observed = actions
        .requests
        .observe(
            &checkout,
            &record.link.request,
            record.viewer.as_ref(),
            fresh,
        )
        .await;
    match &observed.detail {
        Ok(detail) if !record.matches_request(detail) => Ok(None),
        Err(HostingError::NotAvailable | HostingError::Refused | HostingError::Host(_)) => Ok(None),
        _ => Ok(Some(observed)),
    }
}

async fn pause(
    actions: &Actions,
    session: SessionId,
    record: &mut PortableLink,
) -> Result<(), HandlerError> {
    if record.link.watch != RequestWatch::Off {
        record.link.paused = true;
        record.position.grant = None;
    }
    if record.cleanup_pending() {
        record.link.cleanup_result = Some(
            held_result(
                &actions.git,
                &actions.reads,
                session,
                record,
                "Worktree kept · Check repository access",
            )
            .await
            .map_err(read_failure)?,
        );
    }
    Ok(())
}

/// Recheck host access and settlement before a queued update can start work. The caller holds
/// delivery. Never wait on a provider's session transition from its own callback.
pub(crate) async fn verify(
    actions: &Actions,
    session: SessionId,
    record: &PortableLink,
) -> Result<bool, HandlerError> {
    let mut updated = record.clone();
    if let Some(observed) = observe(actions, session, record, true).await? {
        let detail = observed.detail.map_err(read_failure)?;
        if observed.changes.has_changed().unwrap_or(true) {
            return Err(read_failure(HostingError::Connection(
                "Request changed during refresh".into(),
            )));
        }
        if detail.state == ChangeRequestState::Open {
            return Ok(true);
        }
        actions
            .settle_request(session, &mut updated, &detail)
            .await?;
    } else {
        pause(actions, session, &mut updated).await?;
    }
    let Ok(_transition) = actions.transition_lock.try_acquire(session) else {
        return Err(super::unavailable("Session busy"));
    };
    actions.save(session, record, &updated).await?;
    Ok(false)
}

impl Worker {
    async fn run(&self) {
        let mut leases = Watches::new();
        while !self.stop.is_cancelled() {
            let retry_queue = self.messages.withdraw_stale_requests().await;
            let retry = match self.refresh(&mut leases).await {
                Ok(retry) => retry,
                Err(error) => {
                    tracing::warn!(
                        error = &error as &(dyn Error + 'static),
                        "could not load watched requests"
                    );
                    true
                }
            };
            let deadline = if retry {
                Some(Instant::now() + LOCAL_RETRY)
            } else {
                leases
                    .values()
                    .map(|lease| lease.refresh_at)
                    .chain(retry_queue.then(|| Instant::now() + LOCAL_RETRY))
                    .min()
            };
            let changes = stream::FuturesUnordered::new();
            for lease in leases.values() {
                // Observe on a clone so the lease's version remains dirty until it is reread.
                let mut signal = lease.changes.clone();
                changes.push(async move { signal.changed().await });
            }
            tokio::select! {
                () = self.stop.cancelled() => return,
                () = self.actions.watch_wake.notified() => self.actions.requests.links_reset(),
                _ = changes.into_future(), if !leases.is_empty() && !retry => {},
                () = async { if let Some(at) = deadline { sleep_until(at).await; } },
                    if deadline.is_some() => {},
            }
        }
    }

    async fn refresh(&self, leases: &mut Watches) -> Result<bool, LinkError> {
        let demand = self
            .actions
            .reads
            .read(ReadLength::Short, links::demand)
            .await?;
        let mut next = Watches::with_capacity(demand.len());
        let mut due = Vec::new();
        for (session, record) in demand {
            if record.link.paused && record.watch_grant().is_none() && !record.cleanup_pending() {
                continue;
            }
            let key = (session, record.link.request.clone());
            if let Some(prior) = leases.get(&key)
                && prior.record == record
                && prior.refresh_at > Instant::now()
                && matches!(prior.changes.has_changed(), Ok(false))
            {
                let prior = leases.remove(&key).expect("the lease was just read");
                next.insert(key, prior);
                continue;
            }
            due.push((session, record));
        }
        let mut retry = false;
        let mut reads = stream::iter(due)
            .map(|(session, record)| self.read(session, record))
            .buffer_unordered(PARALLEL_READS);
        while let Some(result) = reads.next().await {
            match result {
                Ok(Some((session, lease))) => {
                    next.insert((session, lease.record.link.request.clone()), lease);
                }
                Ok(None) => {}
                Err(error) => {
                    retry = true;
                    tracing::warn!(
                        error = &error as &(dyn Error + 'static),
                        "could not apply a watched request update"
                    );
                }
            }
        }
        *leases = next;
        Ok(retry)
    }

    async fn read(
        &self,
        session: SessionId,
        mut previous: PortableLink,
    ) -> Result<Option<(SessionId, Lease)>, HandlerError> {
        let Some(observation) = self
            .stop
            .run_until_cancelled(std::pin::pin!(observe(
                &self.actions,
                session,
                &previous,
                false
            )))
            .await
        else {
            return Ok(None);
        };
        let mut updated = previous.clone();
        let Some(Observation {
            detail,
            reader,
            refresh_at,
            changes,
        }) = observation?
        else {
            pause(&self.actions, session, &mut updated).await?;
            self.persist(session, &previous, &updated, None).await?;
            return Ok(None);
        };
        match detail {
            Ok(detail) => {
                if changes.has_changed().unwrap_or(true) {
                    return Ok(Some((
                        session,
                        Lease {
                            _reader: reader,
                            changes,
                            refresh_at,
                            record: previous,
                        },
                    )));
                }
                if previous.link.merged || detail.state != ChangeRequestState::Open {
                    self.actions
                        .settle_request(session, &mut updated, &detail)
                        .await?;
                    if updated != previous {
                        self.persist(session, &previous, &updated, None).await?;
                    }
                    if detail.state == ChangeRequestState::Merged && updated.cleanup_pending() {
                        let _delivery = self.actions.deliveries.acquire(session).await;
                        let _held = self.actions.transition_lock.acquire(session).await;
                        self.actions.require_owner(session).await?;
                        self.worktrees
                            .cleanup_merged(session, &updated, &detail, &self.actions.checkout_lock)
                            .await
                            .map_err(read_failure)?;
                        self.actions
                            .requests
                            .link_changed(session, &updated.link.request);
                    }
                    return Ok(None);
                }
                // A provider sign-out suspends only paid delivery. Retain the cursor and
                // hosting grant so restoring access needs no second opt-in.
                if previous.watch_grant().is_some()
                    && let Some(available) =
                        self.messages.request_account_available(session).await?
                    && previous.link.paused == available
                {
                    updated.link.paused = !available;
                    self.persist(session, &previous, &updated, None).await?;
                    previous = updated.clone();
                }
                if updated.link.watch != RequestWatch::Off && !updated.link.paused {
                    let updates = updated.position.advance(&detail);
                    if let Err(error) = self.deliver(session, &previous, &updated, updates).await {
                        // A full queue does not justify another host fetch. Retry this exact
                        // observation while keeping the shared cache and backoff alive.
                        tracing::warn!(
                            error = &error as &(dyn Error + 'static),
                            "could not deliver a watched request update"
                        );
                        return Ok(Some((
                            session,
                            Lease {
                                _reader: reader,
                                changes,
                                refresh_at: Instant::now() + LOCAL_RETRY,
                                record: previous,
                            },
                        )));
                    }
                }
            }
            Err(error) => {
                tracing::debug!(
                    error = &error as &(dyn Error + 'static),
                    "waiting for the request reader to retry"
                );
            }
        }
        Ok(Some((
            session,
            Lease {
                _reader: reader,
                changes,
                refresh_at,
                record: updated,
            },
        )))
    }

    async fn deliver(
        &self,
        session: SessionId,
        previous: &PortableLink,
        updated: &PortableLink,
        changes: Updates,
    ) -> Result<(), HandlerError> {
        let request = &updated.link.request;
        let summary = summary(request, &changes);
        if let Some(label) = summary.as_ref()
            && updated.watch_grant().is_some()
            && !changes.notify_only
            && label.as_str().len() + request.url.0.as_str().len() <= 2048
        {
            // Never splice review text, branch names or check output into an instruction.
            return self
                .messages
                .request_update(session, previous, updated, label.as_str().to_owned())
                .await;
        }
        if updated != previous {
            self.persist(session, previous, updated, summary).await?;
        }
        Ok(())
    }

    async fn persist(
        &self,
        session: SessionId,
        previous: &PortableLink,
        updated: &PortableLink,
        summary: Option<NonEmptyText>,
    ) -> Result<(), HandlerError> {
        let _delivery = self.actions.deliveries.acquire(session).await;
        let _held = self.actions.transition_lock.acquire(session).await;
        self.actions.require_owner(session).await?;
        let statements = vec![
            session_exists_statement(&session),
            writable_statement(session),
            links::replace(session, previous, updated),
        ];
        if let Some(summary) = summary {
            let notice = SessionNotice::RequestUpdated {
                session_id: session,
                request: updated.link.request.clone(),
                summary,
            };
            let event =
                SessionEvent::SessionNoticePosted(SessionNoticePostedPayload::Notice(notice));
            self.actions
                .appender
                .append(
                    SessionEventDraft::of_session(session, &event).map_err(read_failure)?,
                    SessionEventLinkage {
                        transactional_prelude: statements,
                        ..SessionEventLinkage::default()
                    },
                )
                .await
                .map_err(read_failure)?;
        } else {
            self.actions
                .writer
                .write(statements)
                .await
                .map_err(read_failure)?;
        }
        if previous.link != updated.link {
            self.actions
                .requests
                .link_changed(session, &updated.link.request);
        }
        if previous.position.grant != updated.position.grant
            || previous.link.paused != updated.link.paused
        {
            self.actions.watch_wake.notify_one();
        }
        Ok(())
    }
}

fn summary(request: &ChangeRequestIdentity, changes: &Updates) -> Option<NonEmptyText> {
    let mut parts = Vec::new();
    for (count, noun) in [
        (changes.comments, "new comment"),
        (changes.failures, "failed check"),
    ] {
        if count > 0 {
            let suffix = if count == 1 { "" } else { "s" };
            parts.push(format!("{count} {noun}{suffix}"));
        }
    }
    if changes.conflict {
        parts.push("Merge conflict".into());
    }
    if parts.is_empty() {
        return None;
    }
    let prefix = match request.host_kind {
        GitHostKind::Github => '#',
        GitHostKind::Gitlab => '!',
    };
    let repo = request.repository()?;
    NonEmptyText::new(format!(
        "{repo} {prefix}{} · {}",
        request.number.get(),
        parts.join(" · ")
    ))
}
