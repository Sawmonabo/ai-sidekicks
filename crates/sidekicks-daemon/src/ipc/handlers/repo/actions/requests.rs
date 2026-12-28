//! Branch discovery belongs to its checkout. A direct request belongs to its execution
//! environment, host and account, shared across visible panes and background watches.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;

use futures::FutureExt as _;
use futures::future::BoxFuture;
use sidekicks_contracts::event::registry::SessionEventType;
use sidekicks_contracts::git::hosting::{
    ChangeRequestDetail, ChangeRequestFrame, ChangeRequestIdentity, ChangeRequestReadDepth,
    ChangeRequestState, ChangeRequestSummary, GitChangeRequestSubscribeRequest,
};
use sidekicks_contracts::git::methods::GitChangeRequestSubscribe;
use sidekicks_contracts::git::shared::HostHandle;
use sidekicks_contracts::jsonrpc::streaming::{SubscribeAcknowledgmentResponse, SubscriptionId};
use sidekicks_contracts::place::Place;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_ipc::registry::{
    HandlerContext, HandlerError, MethodRegistryBuilder, RegistrationError,
};
use sidekicks_ipc::stream::feed::{Feed, SendGate};
use sidekicks_std::mutex_lock::lock;
use sidekicks_std::retry::jitter::{draw_jitter_sample, spread_either_way};
use sidekicks_store::events::session::followers::{FollowerAttachment, SessionEventFollowers};
use sidekicks_workspace::git::actions::{ActionError, Checkout};
use sidekicks_workspace::git::links;
use sidekicks_workspace::git::process::hosting::{GitHosting, HostingError, SummaryCache};
use sidekicks_workspace::working_folder::WorkingFolderReadError;
use tokio::sync::{Mutex as AsyncMutex, Notify, broadcast, watch};
use tokio::time::{Instant, sleep_until};

use super::Actions;

const ACTIVE: Duration = Duration::from_secs(60);
const SETTLED: Duration = Duration::from_secs(300);
const MAX_RETRY: Duration = Duration::from_secs(120);

#[derive(Clone, PartialEq, Eq, Hash)]
struct Key {
    place: Option<Place>,
    root: Option<PathBuf>,
    request: Option<ChangeRequestIdentity>,
    account: Option<(String, HostHandle)>,
    depth: ChangeRequestReadDepth,
}

/// Readers live only as long as their subscriptions or explicit watches.
pub(super) struct Readers {
    readers: Mutex<HashMap<Key, Weak<Reader>>>,
    links: broadcast::Sender<(SessionId, ChangeRequestIdentity)>,
}

impl Default for Readers {
    fn default() -> Self {
        Self {
            readers: Mutex::default(),
            links: broadcast::channel(32).0,
        }
    }
}

/// A request read and the lease that keeps its cache and retry budget alive.
pub(super) struct Observation {
    /// Only a current frame may authorize a delivery.
    pub(super) detail: Result<ChangeRequestDetail, HostingError>,
    /// Shared by active watches and visible Review panes.
    pub(super) reader: Arc<Reader>,
    /// Earliest next scheduled read.
    pub(super) refresh_at: Instant,
    /// Explicit invalidations and refreshes by another subscriber.
    pub(super) changes: watch::Receiver<u64>,
}

/// One account and request in one execution environment.
pub(super) struct Reader {
    latest: AsyncMutex<Latest>,
    changed: watch::Sender<u64>,
}

struct Latest {
    frame: ChangeRequestFrame,
    cache: SummaryCache,
    revision: u64,
    applied: u64,
    refresh_at: Instant,
    retry: Duration,
    limited_until: Option<Instant>,
    access_lost: bool,
}

struct Subscription {
    actions: Arc<Actions>,
    request: GitChangeRequestSubscribeRequest,
    reader: Option<Arc<Reader>>,
    initial: Option<Checkout>,
    seen: u64,
    wake: Arc<Notify>,
    links: broadcast::Receiver<(SessionId, ChangeRequestIdentity)>,
    _events: FollowerAttachment,
}

/// Attaches the hosted request subscription and its session event wakes.
pub(super) fn register(
    builder: &mut MethodRegistryBuilder,
    actions: &Arc<Actions>,
    followers: Arc<SessionEventFollowers>,
) -> Result<(), RegistrationError> {
    let actions = Arc::clone(actions);
    builder.register_subscription::<GitChangeRequestSubscribe, _>(
        move |request: GitChangeRequestSubscribeRequest,
              _: HandlerContext,
              subscription_id: SubscriptionId| {
            let actions = Arc::clone(&actions);
            let wake = Arc::new(Notify::new());
            let events = follow(&followers, request.session_id, Arc::clone(&wake));
            async move {
                let mut subscription = Subscription {
                    links: actions.requests.links.subscribe(),
                    actions,
                    request,
                    reader: None,
                    initial: None,
                    seen: 0,
                    wake,
                    _events: events,
                };
                subscription.initial = subscription.checkout().await?;
                if let Some(selected) = subscription.request.request.take() {
                    subscription.request.request =
                        Some(super::links::canonical(selected).map_err(super::review::refusal)?);
                }
                let feed: Box<dyn Feed<Emission = ChangeRequestFrame>> = Box::new(subscription);
                Ok((SubscribeAcknowledgmentResponse { subscription_id }, feed))
            }
            .boxed()
        },
    )
}

impl Readers {
    /// Re-emit the current frame so subscribers can reread local choices without polling a host.
    pub(super) fn link_changed(&self, session: SessionId, request: &ChangeRequestIdentity) {
        let _ = self.links.send((session, request.clone()));
    }

    /// Refresh the checkout and its affected direct readers. A hosted review has an exact
    /// target. A local or provider action may have changed any request in this environment.
    pub(super) fn refresh(
        &self,
        (place, root): (Option<&Place>, &Path),
        target: Option<&ChangeRequestIdentity>,
    ) {
        for (key, reader) in lock(&self.readers).iter() {
            if key.place.as_ref() == place
                && key.root.as_deref().is_none_or(|checkout| checkout == root)
                && key
                    .request
                    .as_ref()
                    .zip(target)
                    .is_none_or(|(request, selected)| request == selected)
                && let Some(reader) = reader.upgrade()
            {
                reader.changed.send_modify(|version| *version += 1);
            }
        }
    }

    fn for_checkout(
        &self,
        checkout: &Checkout,
        request: Option<&ChangeRequestIdentity>,
        depth: ChangeRequestReadDepth,
        source: &Result<(GitHosting<'_>, HostHandle), HostingError>,
    ) -> Arc<Reader> {
        let (place, root) = checkout.folder();
        let key = Key {
            place: place.cloned(),
            root: (request.is_none() || source.is_err()).then(|| root.to_owned()),
            request: request.cloned(),
            account: source
                .as_ref()
                .ok()
                .map(|(host, viewer)| (host.repository().to_owned(), viewer.clone())),
            depth,
        };
        let mut readers = lock(&self.readers);
        if let Some(reader) = readers.get(&key).and_then(Weak::upgrade) {
            return reader;
        }
        readers.retain(|_, reader| reader.strong_count() > 0);
        let reader = Arc::new(Reader {
            latest: AsyncMutex::new(Latest {
                frame: empty(depth, None),
                cache: SummaryCache::default(),
                revision: 0,
                applied: 0,
                refresh_at: Instant::now(),
                retry: Duration::from_secs(1),
                limited_until: None,
                access_lost: false,
            }),
            changed: watch::Sender::new(0),
        });
        readers.insert(key, Arc::downgrade(&reader));
        reader
    }

    /// A watch keeps this reader alive until the next refresh. Never deliver from a stale frame.
    pub(super) async fn observe(
        &self,
        checkout: &Checkout,
        request: &ChangeRequestIdentity,
        fresh: bool,
    ) -> Observation {
        let source = async {
            let host = checkout.request_host(request).await?;
            let viewer = host.viewer().await?;
            Ok((host, viewer))
        }
        .await;
        let reader = self.for_checkout(
            checkout,
            Some(request),
            ChangeRequestReadDepth::Full,
            &source,
        );
        let mut latest = reader.latest.lock().await;
        let failure = latest.refresh(&reader, source, Some(request), fresh).await;
        let changes = reader.changed.subscribe();
        let refresh_at = latest.refresh_at;
        let detail = match failure {
            Some(error) => Err(error),
            None if latest.access_lost => Err(HostingError::NotAvailable),
            None if *changes.borrow() != latest.applied => Err(HostingError::Connection(
                "Request changed during refresh".into(),
            )),
            None => match &latest.frame {
                ChangeRequestFrame::Full {
                    requests,
                    last_read_failed_at: None,
                    ..
                } => requests.first().cloned().ok_or(HostingError::NotAvailable),
                ChangeRequestFrame::Full { .. } => Err(HostingError::Limited {
                    wait: refresh_at.saturating_duration_since(Instant::now()),
                    message: "Waiting to refresh the request".into(),
                }),
                ChangeRequestFrame::Summary { .. } => Err(HostingError::Refused),
            },
        };
        drop(latest);
        Observation {
            detail,
            reader,
            refresh_at,
            changes,
        }
    }
}

impl Subscription {
    async fn checkout(&self) -> Result<Option<Checkout>, HandlerError> {
        let result = Checkout::open(
            self.actions.git.clone(),
            Arc::clone(&self.actions.reads),
            self.request.session_id,
        )
        .await;
        match result {
            Ok(checkout) => Ok(Some(checkout)),
            Err(ActionError::Unavailable) => Ok(None),
            Err(ActionError::Folder(WorkingFolderReadError::Refused(error))) => Err(error.into()),
            Err(error) => Err(HandlerError::Internal(error.into())),
        }
    }

    async fn source<'a>(
        &'a self,
        checkout: &'a Checkout,
    ) -> Result<(GitHosting<'a>, HostHandle), HostingError> {
        let host = if let Some(request) = self.request.request.as_ref() {
            links::selected_host(
                &self.actions.git,
                checkout.folder(),
                &self.actions.reads,
                self.request.session_id,
                request,
                false,
            )
            .await?
        } else {
            checkout.hosting().await?
        };
        let viewer = host.viewer().await?;
        Ok((host, viewer))
    }

    async fn bind(&mut self, checkout: &Checkout, refresh: bool) {
        let request = self.request.request.as_ref();
        let depth = if request.is_some() {
            ChangeRequestReadDepth::Full
        } else {
            self.request.depth
        };
        let source = self.source(checkout).await;
        let reader = self
            .actions
            .requests
            .for_checkout(checkout, request, depth, &source);
        {
            let mut latest = reader.latest.lock().await;
            // Read failures are sent in the frame, with the next attempt owned here.
            let _failure = latest.refresh(&reader, source, request, refresh).await;
        }
        if self
            .reader
            .as_ref()
            .is_none_or(|prior| !Arc::ptr_eq(prior, &reader))
        {
            self.seen = 0;
        }
        self.reader = Some(reader);
    }

    // A lagged subscriber rereads all local choices. Otherwise only the current session or
    // another session linked to this exact request can change what the pane shows.
    fn link_update(
        &mut self,
        update: Result<(SessionId, ChangeRequestIdentity), broadcast::error::RecvError>,
    ) {
        if let Ok((session, request)) = update
            && session != self.request.session_id
            && self.request.request.as_ref() != Some(&request)
        {
            return;
        }
        self.seen = 0;
    }

    async fn emission(&self, frame: ChangeRequestFrame) -> ChangeRequestFrame {
        let ChangeRequestFrame::Full {
            requests,
            host_kind,
            read_at,
            last_read_failed_at,
        } = &frame
        else {
            return frame;
        };
        if let Some(selected) = &self.request.request
            && last_read_failed_at.is_none()
            && let Some(detail) = requests.first()
            && detail.state != ChangeRequestState::Open
        {
            let session = self.request.session_id;
            let _delivery = self.actions.deliveries.acquire(session).await;
            let _held = self.actions.transition_lock.acquire(session).await;
            if let Err(error) = self
                .actions
                .record_settlement(session, selected, detail)
                .await
            {
                tracing::warn!(
                    error = &error as &(dyn std::error::Error + 'static),
                    "could not retain request settlement"
                );
            }
        }
        if self.request.depth == ChangeRequestReadDepth::Summary {
            return ChangeRequestFrame::Summary {
                requests: requests
                    .iter()
                    .map(|detail| ChangeRequestSummary {
                        number: detail.number,
                        state: detail.state,
                        is_draft: detail.is_draft,
                        mergeable: detail.mergeable,
                        review_decision: detail.review_decision,
                        url: Some(detail.url.clone()),
                    })
                    .collect(),
                host_kind: *host_kind,
                read_at: read_at.clone(),
                last_read_failed_at: last_read_failed_at.clone(),
            };
        }
        frame
    }
}

impl Feed for Subscription {
    type Emission = ChangeRequestFrame;

    fn next<'a>(
        &'a mut self,
        gate: &'a dyn SendGate,
    ) -> BoxFuture<'a, Result<Option<ChangeRequestFrame>, HandlerError>> {
        async move {
            if gate.ready().await.is_err() {
                return Ok(None);
            }
            if let Some(checkout) = self.initial.take() {
                self.bind(&checkout, false).await;
            }
            loop {
                let refresh = if let Some(reader) = &self.reader {
                    let mut changed = reader.changed.subscribe();
                    let latest = reader.latest.lock().await;
                    let invalidated = *changed.borrow_and_update() != latest.applied;
                    let limited = latest
                        .limited_until
                        .is_some_and(|until| until > Instant::now());
                    if latest.revision != self.seen && (limited || !invalidated) {
                        self.seen = latest.revision;
                        let frame = latest.frame.clone();
                        drop(latest);
                        return Ok(Some(self.emission(frame).await));
                    }
                    let due = latest.refresh_at;
                    drop(latest);
                    if invalidated && !limited {
                        false
                    } else {
                        tokio::select! {
                            () = sleep_until(due) => false,
                            () = self.wake.notified(), if !limited => true,
                            _ = changed.changed() => continue,
                            update = self.links.recv() => {
                                self.link_update(update);
                                continue;
                            }
                        }
                    }
                } else {
                    if self.seen == 0 {
                        self.seen = 1;
                        return Ok(Some(empty(self.request.depth, Some(WireInstant::now()))));
                    }
                    tokio::select! {
                        () = self.wake.notified() => true,
                        update = self.links.recv() => {
                            self.link_update(update);
                            continue;
                        }
                    }
                };
                if let Some(checkout) = self.checkout().await? {
                    self.bind(&checkout, refresh).await;
                } else {
                    self.reader = None;
                    self.seen = 0;
                }
            }
        }
        .boxed()
    }
}

impl Latest {
    async fn refresh(
        &mut self,
        reader: &Reader,
        source: Result<(GitHosting<'_>, HostHandle), HostingError>,
        request: Option<&ChangeRequestIdentity>,
        refresh: bool,
    ) -> Option<HostingError> {
        let version = *reader.changed.borrow();
        let invalidated = version != self.applied;
        let now = Instant::now();
        // A failed handoff wakes the other readers. A fresh check may bypass a successful
        // frame's lifetime, but must wait for the same retry as every other subscriber.
        let failed = match &self.frame {
            ChangeRequestFrame::Full {
                last_read_failed_at,
                ..
            }
            | ChangeRequestFrame::Summary {
                last_read_failed_at,
                ..
            } => last_read_failed_at.is_some(),
        };
        if self.limited_until.is_some_and(|until| until > now)
            || ((!refresh || failed) && !invalidated && now < self.refresh_at)
        {
            return None;
        }
        if refresh || invalidated {
            self.cache = SummaryCache::default();
        }
        let result = match source {
            Ok((host, viewer)) => self.read(&host, &viewer, request).await,
            Err(error) => Err(error),
        };
        self.revision += 1;
        self.applied = version;
        let now = Instant::now();
        self.limited_until = None;
        self.access_lost = matches!(
            &result,
            Err(HostingError::NotAvailable | HostingError::Refused | HostingError::Host(_))
        );
        if self.access_lost {
            let depth = match self.frame {
                ChangeRequestFrame::Full { .. } => ChangeRequestReadDepth::Full,
                ChangeRequestFrame::Summary { .. } => ChangeRequestReadDepth::Summary,
            };
            let read_at = matches!(&result, Err(HostingError::NotAvailable)).then(WireInstant::now);
            self.frame = empty(depth, read_at);
            self.cache = SummaryCache::default();
        }
        match &result {
            Ok(()) | Err(HostingError::NotAvailable) => {
                let settled = matches!(&self.frame, ChangeRequestFrame::Full { requests, .. }
                if !requests.is_empty() && requests.iter().all(|row| {
                    row.state != ChangeRequestState::Open
                }));
                self.refresh_at = now + if settled { SETTLED } else { ACTIVE };
                self.retry = Duration::from_secs(1);
            }
            Err(error) => {
                let spread = spread_either_way(0.2, draw_jitter_sample());
                let delay = self.retry.mul_f64(spread).min(MAX_RETRY);
                self.retry = self.retry.mul_f64(1.6).min(MAX_RETRY);
                self.refresh_at = now + delay;
                if let HostingError::Limited { wait, .. } = error {
                    let until = now.checked_add(*wait).unwrap_or(now + ACTIVE);
                    self.limited_until = Some(until);
                    self.refresh_at = self.refresh_at.max(until);
                }
                match &mut self.frame {
                    ChangeRequestFrame::Full {
                        last_read_failed_at,
                        ..
                    }
                    | ChangeRequestFrame::Summary {
                        last_read_failed_at,
                        ..
                    } => {
                        *last_read_failed_at = Some(WireInstant::now());
                    }
                }
            }
        }
        reader.changed.send_modify(|_| {});
        result.err()
    }

    async fn read(
        &mut self,
        host: &GitHosting<'_>,
        viewer: &HostHandle,
        request: Option<&ChangeRequestIdentity>,
    ) -> Result<(), HostingError> {
        match &mut self.frame {
            ChangeRequestFrame::Summary {
                requests,
                host_kind,
                read_at,
                last_read_failed_at,
            } => {
                let branch = host.branch().await?.ok_or(HostingError::NotAvailable)?;
                if let Some(rows) = host.refresh(&branch, viewer, &mut self.cache).await? {
                    *requests = rows;
                }
                *host_kind = Some(host.kind());
                *read_at = Some(WireInstant::now());
                *last_read_failed_at = None;
            }
            ChangeRequestFrame::Full {
                requests,
                host_kind,
                read_at,
                last_read_failed_at,
            } => {
                let rows = if let Some(request) = request {
                    vec![host.detail(request.number).await?]
                } else {
                    let branch = host.branch().await?.ok_or(HostingError::NotAvailable)?;
                    host.details(&branch).await?
                };
                if rows
                    .iter()
                    .any(|row| row.review_context.viewer_id != *viewer)
                {
                    return Err(HostingError::NotAvailable);
                }
                *requests = rows;
                *host_kind = Some(host.kind());
                *read_at = Some(WireInstant::now());
                *last_read_failed_at = None;
            }
        }
        Ok(())
    }
}

fn empty(depth: ChangeRequestReadDepth, read_at: Option<WireInstant>) -> ChangeRequestFrame {
    match depth {
        ChangeRequestReadDepth::Summary => ChangeRequestFrame::Summary {
            requests: Vec::new(),
            host_kind: None,
            read_at,
            last_read_failed_at: None,
        },
        ChangeRequestReadDepth::Full => ChangeRequestFrame::Full {
            requests: Vec::new(),
            host_kind: None,
            read_at,
            last_read_failed_at: None,
        },
    }
}

fn follow(
    followers: &Arc<SessionEventFollowers>,
    session: SessionId,
    wake: Arc<Notify>,
) -> FollowerAttachment {
    followers.follow_all(move |event| {
        if event.envelope.session_id() != session {
            return Ok(());
        }
        let payload = event.envelope.payload();
        let kind = event.envelope.event_type();
        if matches!(
            kind,
            SessionEventType::WorkspacePrepared
                | SessionEventType::SessionBranchChanged
                | SessionEventType::SessionSweptToCheckout
                | SessionEventType::WorkspaceRootLost
                | SessionEventType::WorktreeBound
                | SessionEventType::RepoMountHealthChanged
        ) || (kind == SessionEventType::GitSettled
            && match payload.get("cause").and_then(serde_json::Value::as_str) {
                Some("pushed") => true,
                Some("committed") => event.envelope.run().is_some(),
                // Hosting commands invalidate both depths together through Readers.
                _ => false,
            })
        {
            wake.notify_one();
        }
        Ok(())
    })
}
