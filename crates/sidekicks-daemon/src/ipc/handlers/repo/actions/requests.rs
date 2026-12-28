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
    ChangeRequestState, ChangeRequestSummary, GitChangeRequestSubscribeRequest, GitHostKind,
};
use sidekicks_contracts::git::local::GitBranchContextReadResponse;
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
use tokio::sync::{Mutex as AsyncMutex, Notify, OnceCell, broadcast, watch};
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

// The viewer query itself consumes the host's budget, before an account key is known.
#[derive(Clone, PartialEq, Eq, Hash)]
struct Endpoint {
    place: Option<Place>,
    hostname: String,
}

impl Endpoint {
    fn new(checkout: &Checkout, repository: &str) -> Self {
        Self {
            place: checkout.folder().0.cloned(),
            hostname: repository
                .split('/')
                .next()
                .unwrap_or_default()
                .to_ascii_lowercase(),
        }
    }
}

type ViewerKey = (Endpoint, GitHostKind, PathBuf);

enum SourceError {
    Host(HostingError),
    Waiting(Instant),
}

impl From<HostingError> for SourceError {
    fn from(error: HostingError) -> Self {
        Self::Host(error)
    }
}

/// Readers live only as long as their subscriptions or explicit watches.
pub(super) struct Readers {
    readers: Mutex<HashMap<Key, Weak<Reader>>>,
    cooldowns: Mutex<HashMap<Endpoint, Instant>>,
    viewers: Mutex<HashMap<ViewerKey, Weak<OnceCell<HostHandle>>>>,
    links: broadcast::Sender<LinkUpdate>,
}

impl Default for Readers {
    fn default() -> Self {
        Self {
            readers: Mutex::default(),
            cooldowns: Mutex::default(),
            viewers: Mutex::default(),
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
    key: Key,
    latest: AsyncMutex<Latest>,
    changed: watch::Sender<u64>,
}

struct Latest {
    frame: ChangeRequestFrame,
    cache: SummaryCache,
    summary_branch: Option<String>,
    revision: u64,
    applied: u64,
    refresh_at: Instant,
    retry: Duration,
    limited_until: Option<Instant>,
    access_lost: bool,
}

type LinkUpdate = Option<(SessionId, ChangeRequestIdentity)>;

struct Subscription {
    actions: Arc<Actions>,
    request: GitChangeRequestSubscribeRequest,
    reader: Option<Arc<Reader>>,
    initial: Option<Checkout>,
    seen: u64,
    redisplay: bool,
    wake: Arc<Notify>,
    links: broadcast::Receiver<LinkUpdate>,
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
                    redisplay: false,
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
        let _ = self.links.send(Some((session, request.clone())));
    }

    /// A transfer can replace the entire relationship set, including implicit openings.
    pub(super) fn links_reset(&self) {
        let _ = self.links.send(None);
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
        account: Option<(String, HostHandle)>,
    ) -> Arc<Reader> {
        let (place, root) = checkout.folder();
        let key = Key {
            place: place.cloned(),
            root: (request.is_none() || account.is_none()).then(|| root.to_owned()),
            request: request.cloned(),
            account,
            depth,
        };
        let mut readers = lock(&self.readers);
        if let Some(reader) = readers.get(&key).and_then(Weak::upgrade) {
            return reader;
        }
        readers.retain(|_, reader| reader.strong_count() > 0);
        let reader = Arc::new(Reader {
            key: key.clone(),
            latest: AsyncMutex::new(Latest {
                frame: empty(depth, None),
                cache: SummaryCache::default(),
                summary_branch: None,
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

    fn check_budget(&self, endpoint: &Endpoint) -> Result<(), SourceError> {
        let now = Instant::now();
        let mut deadlines = lock(&self.cooldowns);
        deadlines.retain(|_, until| *until > now);
        match deadlines.get(endpoint) {
            Some(&until) => Err(SourceError::Waiting(until)),
            None => Ok(()),
        }
    }

    fn delay(&self, endpoint: &Endpoint, until: Instant) -> Instant {
        *lock(&self.cooldowns)
            .entry(endpoint.clone())
            .and_modify(|at| *at = (*at).max(until))
            .or_insert(until)
    }

    // Publish the actual server deadline before a cached failure can suppress a refresh.
    // Waiting on the local budget must never restart this timer.
    fn source_error(&self, endpoint: &Endpoint, error: HostingError) -> SourceError {
        if let HostingError::Limited { wait, .. } = error {
            let now = Instant::now();
            let until = now
                .checked_add(wait.max(Duration::from_secs(1)))
                .unwrap_or(now + ACTIVE);
            SourceError::Waiting(self.delay(endpoint, until))
        } else {
            SourceError::Host(error)
        }
    }

    async fn viewer(
        &self,
        endpoint: &Endpoint,
        root: &Path,
        host: &GitHosting<'_>,
        fresh: bool,
    ) -> Result<HostHandle, SourceError> {
        let read = || async {
            self.check_budget(endpoint)?;
            host.viewer()
                .await
                .map_err(|error| self.source_error(endpoint, error))
        };
        // The last concurrent caller drops the result. Dispatch never joins an
        // earlier identity check, even in the same checkout.
        if fresh {
            return read().await;
        }
        let key = (endpoint.clone(), host.kind(), root.to_owned());
        let pending = {
            let mut viewers = lock(&self.viewers);
            viewers.retain(|_, pending| pending.strong_count() > 0);
            let slot = viewers.entry(key).or_default();
            slot.upgrade()
                .filter(|pending| pending.get().is_none())
                .unwrap_or_else(|| {
                    let pending = Arc::new(OnceCell::new());
                    *slot = Arc::downgrade(&pending);
                    pending
                })
        };
        pending.get_or_try_init(read).await.cloned()
    }

    // Use a previous account only to report a transient failure on its own cached frame.
    // A successful read must first identify its viewer, even after a previous denial.
    async fn load(
        &self,
        checkout: &Checkout,
        request: Option<&ChangeRequestIdentity>,
        depth: ChangeRequestReadDepth,
        selection: Option<(&Actions, SessionId)>,
        previous: Option<(&str, &HostHandle)>,
        refresh: bool,
    ) -> (Arc<Reader>, Option<HostingError>) {
        let mut endpoint = None;
        let mut repository = None;
        let source: Result<(GitHosting<'_>, HostHandle), SourceError> = async {
            let host = if let Some(request) = request {
                let repo = request.repository().ok_or(HostingError::Refused)?;
                repository = Some(repo.to_owned());
                let selected = endpoint.insert(Endpoint::new(checkout, repo));
                self.check_budget(selected)?;
                if let Some((actions, session)) = selection {
                    links::selected_host(
                        &actions.git,
                        checkout.folder(),
                        &actions.reads,
                        actions.damage.as_ref(),
                        session,
                        request,
                        false,
                    )
                    .await
                    .map_err(|error| self.source_error(selected, error))?
                } else {
                    checkout.request_host(request).await?
                }
            } else {
                let host = checkout.hosting().await?;
                repository = Some(host.repository().to_owned());
                endpoint = Some(Endpoint::new(checkout, host.repository()));
                host
            };
            let viewer = self
                .viewer(
                    endpoint.as_ref().expect("a resolved host has an endpoint"),
                    checkout.folder().1,
                    &host,
                    refresh,
                )
                .await?;
            Ok((host, viewer))
        }
        .await;
        let account = match &source {
            Ok((host, viewer)) => Some((host.repository().to_owned(), viewer.clone())),
            Err(SourceError::Host(error)) if !error.is_retryable() => None,
            Err(_) => previous.and_then(|(prior, viewer)| {
                repository
                    .filter(|repo| repo == prior)
                    .map(|repo| (repo, viewer.clone()))
            }),
        };
        let reader = self.for_checkout(checkout, request, depth, account);
        let mut latest = reader.latest.lock().await;
        // Another read may have run while this one resolved its viewer.
        let source = match (endpoint.as_ref(), source) {
            (Some(endpoint), Ok(verified)) => self.check_budget(endpoint).map(|()| verified),
            (_, result) => result,
        };
        let source = match source {
            Ok(verified) => Ok(verified),
            Err(SourceError::Host(error)) => Err(error),
            Err(SourceError::Waiting(until)) => {
                // A local wait is neither a new host failure nor another retry.
                latest.wait_until(&reader, until);
                drop(latest);
                return (reader, Some(waiting(until)));
            }
        };
        let checking_viewer = source.is_err();
        let failure = latest.refresh(&reader, source, request, refresh).await;
        if let Some(endpoint) = endpoint {
            if let Some(until) = latest.limited_until
                && matches!(&failure, Some(HostingError::Limited { .. }))
            {
                self.delay(&endpoint, until);
            } else if checking_viewer && failure.as_ref().is_some_and(HostingError::is_retryable) {
                self.delay(&endpoint, latest.refresh_at);
            }
        }
        drop(latest);
        (reader, failure)
    }

    /// Share Review's viewer, conditional list and host deadline. If the host is
    /// unavailable the local actions still work, without offering a duplicate opening.
    pub(super) async fn ship(
        &self,
        checkout: &Checkout,
        context: &mut GitBranchContextReadResponse,
    ) {
        let depth = ChangeRequestReadDepth::Summary;
        for refresh in [false, true] {
            let (reader, error) = self.load(checkout, None, depth, None, None, refresh).await;
            let latest = reader.latest.lock().await;
            if error.is_some() || latest.access_lost || latest.applied != *reader.changed.borrow() {
                return;
            }
            if let ChangeRequestFrame::Summary {
                host_kind,
                requests,
                last_read_failed_at: None,
                ..
            } = &latest.frame
            {
                if latest.summary_branch.as_deref() != Some(context.head_branch.as_str()) {
                    // The shared frame may still belong to the previous branch.
                    continue;
                }
                context.host_kind = *host_kind;
                context.change_requests.clone_from(requests);
            }
            return;
        }
    }

    /// A watch keeps this reader alive until the next refresh. Never deliver from a stale frame.
    pub(super) async fn observe(
        &self,
        checkout: &Checkout,
        request: &ChangeRequestIdentity,
        previous: Option<&HostHandle>,
        fresh: bool,
    ) -> Observation {
        let (reader, failure) = self
            .load(
                checkout,
                Some(request),
                ChangeRequestReadDepth::Full,
                None,
                request.repository().zip(previous),
                fresh,
            )
            .await;
        let latest = reader.latest.lock().await;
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
                ChangeRequestFrame::Full { .. } => Err(waiting(refresh_at)),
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

    async fn bind(&mut self, checkout: &Checkout, refresh: bool) {
        let request = self.request.request.as_ref();
        let depth = if request.is_some() {
            ChangeRequestReadDepth::Full
        } else {
            self.request.depth
        };
        let previous = self.reader.as_ref().and_then(|reader| {
            let (place, root) = checkout.folder();
            let key = &reader.key;
            if key.place.as_ref() != place || key.root.as_deref().is_some_and(|path| path != root) {
                return None;
            }
            key.account
                .as_ref()
                .map(|(repo, viewer)| (repo.as_str(), viewer))
        });
        let (reader, _) = self
            .actions
            .requests
            .load(
                checkout,
                request,
                depth,
                Some((&self.actions, self.request.session_id)),
                previous,
                refresh,
            )
            .await;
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
    fn link_update(&mut self, update: Result<LinkUpdate, broadcast::error::RecvError>) {
        if let Ok(Some((session, request))) = update
            && session != self.request.session_id
            && self.request.request.as_ref() != Some(&request)
        {
            return;
        }
        self.redisplay = true;
    }

    async fn emission(&self, frame: ChangeRequestFrame, fresh: bool) -> ChangeRequestFrame {
        let ChangeRequestFrame::Full {
            requests,
            host_kind,
            read_at,
            last_read_failed_at,
        } = &frame
        else {
            return frame;
        };
        if fresh
            && let Some(selected) = &self.request.request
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
                    let fresh = latest.revision != self.seen;
                    if (fresh || self.redisplay) && (limited || !invalidated) {
                        self.redisplay = false;
                        self.seen = latest.revision;
                        let frame = latest.frame.clone();
                        drop(latest);
                        return Ok(Some(self.emission(frame, fresh).await));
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
                    if self.seen == 0 || self.redisplay {
                        self.redisplay = false;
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

fn waiting(until: Instant) -> HostingError {
    HostingError::Limited {
        wait: until.saturating_duration_since(Instant::now()),
        message: "Waiting to refresh the request".into(),
    }
}

impl Latest {
    fn mark_failed(&mut self) {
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

    fn wait_until(&mut self, reader: &Reader, until: Instant) {
        if until <= Instant::now() || self.limited_until.is_some_and(|at| at >= until) {
            return;
        }
        self.refresh_at = until;
        self.limited_until = Some(until);
        self.access_lost = false;
        self.mark_failed();
        self.revision += 1;
        reader.changed.send_modify(|_| {});
    }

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
            || ((failed || (!refresh && source.is_ok())) && !invalidated && now < self.refresh_at)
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
                self.mark_failed();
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
                self.summary_branch = Some(branch);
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
