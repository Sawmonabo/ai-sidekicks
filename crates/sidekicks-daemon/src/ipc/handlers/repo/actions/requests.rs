//! The latest hosted read is shared by sessions in the same checkout. Subscribers pull it
//! through their own send gate. No reader task, timer or command outlives the last subscriber.

use std::collections::HashMap;
use std::num::NonZeroUsize;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;

use futures::FutureExt as _;
use futures::future::BoxFuture;
use lru::LruCache;
use sidekicks_contracts::event::registry::SessionEventType;
use sidekicks_contracts::git::hosting::{
    ChangeRequestFrame, ChangeRequestReadDepth, ChangeRequestState,
    GitChangeRequestSubscribeRequest,
};
use sidekicks_contracts::git::methods::GitChangeRequestSubscribe;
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
use sidekicks_workspace::git::process::hosting::{HostingError, SummaryCache, changes_request};
use sidekicks_workspace::working_folder::WorkingFolderReadError;
use tokio::sync::{Mutex as AsyncMutex, Notify, watch};
use tokio::time::{Instant, sleep_until};

use super::Actions;

const ACTIVE: Duration = Duration::from_secs(60);
const SETTLED: Duration = Duration::from_secs(300);
const MAX_RETRY: Duration = Duration::from_secs(120);

#[derive(Clone, PartialEq, Eq, Hash)]
struct Key {
    place: Option<Place>,
    root: PathBuf,
    depth: ChangeRequestReadDepth,
}

/// One active reader per checkout and depth, released with its subscribers.
#[derive(Default)]
pub(super) struct Readers(Mutex<HashMap<Key, Weak<Reader>>>);

struct Reader {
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
}

struct Subscription {
    actions: Arc<Actions>,
    request: GitChangeRequestSubscribeRequest,
    reader: Option<Arc<Reader>>,
    seen: u64,
    wake: Arc<Notify>,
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
                    actions,
                    request,
                    reader: None,
                    seen: 0,
                    wake,
                    _events: events,
                };
                let checkout = subscription.checkout().await?;
                subscription.bind(checkout.as_ref());
                let feed: Box<dyn Feed<Emission = ChangeRequestFrame>> = Box::new(subscription);
                Ok((SubscribeAcknowledgmentResponse { subscription_id }, feed))
            }
            .boxed()
        },
    )
}

impl Readers {
    /// Invalidate both depths for everyone working in the folder where a write just finished.
    pub(super) fn refresh(&self, (place, root): (Option<&Place>, &Path)) {
        for (key, reader) in lock(&self.0).iter() {
            if key.place.as_ref() == place
                && key.root == root
                && let Some(reader) = reader.upgrade()
            {
                reader.changed.send_modify(|version| *version += 1);
            }
        }
    }

    fn for_checkout(&self, checkout: &Checkout, depth: ChangeRequestReadDepth) -> Arc<Reader> {
        let (place, root) = checkout.folder();
        let key = Key {
            place: place.cloned(),
            root: root.to_owned(),
            depth,
        };
        let mut readers = lock(&self.0);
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
            }),
            changed: watch::Sender::new(0),
        });
        readers.insert(key, Arc::downgrade(&reader));
        reader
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

    fn bind(&mut self, checkout: Option<&Checkout>) {
        let reader = checkout.map(|checkout| {
            self.actions
                .requests
                .for_checkout(checkout, self.request.depth)
        });
        if !matches!((&reader, &self.reader), (Some(first), Some(second)) if Arc::ptr_eq(first, second))
        {
            self.seen = 0;
        }
        self.reader = reader;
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
            let mut refresh = false;
            loop {
                let Some(reader) = &self.reader else {
                    if self.seen == 0 {
                        self.seen = 1;
                        return Ok(Some(empty(self.request.depth, Some(WireInstant::now()))));
                    }
                    self.wake.notified().await;
                    let checkout = self.checkout().await?;
                    self.bind(checkout.as_ref());
                    continue;
                };
                let mut changed = reader.changed.subscribe();
                let mut latest = reader.latest.lock().await;
                let version = *changed.borrow_and_update();
                let invalidated = version != latest.applied;
                let now = Instant::now();
                let limited = latest.limited_until.is_some_and(|time| time > now);
                if latest.revision != self.seen && (limited || (!invalidated && !refresh)) {
                    self.seen = latest.revision;
                    return Ok(Some(latest.frame.clone()));
                }
                let due = latest.refresh_at;
                if !limited && (refresh || invalidated || due <= now) {
                    let checkout = self.checkout().await?;
                    let same = checkout.as_ref().is_some_and(|checkout| {
                        Arc::ptr_eq(
                            reader,
                            &self
                                .actions
                                .requests
                                .for_checkout(checkout, self.request.depth),
                        )
                    });
                    if !same {
                        drop(latest);
                        self.bind(checkout.as_ref());
                        continue;
                    }
                    let checkout = checkout.expect("matched current checkout");
                    if refresh || invalidated {
                        latest.cache = SummaryCache::default();
                    }
                    latest.update(&checkout).await;
                    latest.applied = version;
                    // Publish this result even to sessions whose own event log did not change.
                    reader.changed.send_modify(|_| {});
                    self.seen = latest.revision;
                    return Ok(Some(latest.frame.clone()));
                }
                drop(latest);
                tokio::select! {
                    () = sleep_until(due) => refresh = false,
                    () = self.wake.notified() => refresh = true,
                    _ = changed.changed() => refresh = false,
                }
            }
        }
        .boxed()
    }
}

impl Latest {
    async fn update(&mut self, checkout: &Checkout) {
        let result = self.read(checkout).await;
        self.revision += 1;
        let now = Instant::now();
        self.limited_until = None;
        match result {
            Ok(()) | Err(HostingError::NotAvailable) => {
                if result.is_err() {
                    let depth = match self.frame {
                        ChangeRequestFrame::Full { .. } => ChangeRequestReadDepth::Full,
                        ChangeRequestFrame::Summary { .. } => ChangeRequestReadDepth::Summary,
                    };
                    self.frame = empty(depth, Some(WireInstant::now()));
                    self.cache = SummaryCache::default();
                }
                let settled = matches!(&self.frame, ChangeRequestFrame::Full { requests, .. }
                    if !requests.is_empty() && requests.iter().all(|row| row.state != ChangeRequestState::Open));
                self.refresh_at = now + if settled { SETTLED } else { ACTIVE };
                self.retry = Duration::from_secs(1);
            }
            Err(error) => {
                let spread = spread_either_way(0.2, draw_jitter_sample());
                let delay = self.retry.mul_f64(spread).min(MAX_RETRY);
                self.retry = self.retry.mul_f64(1.6).min(MAX_RETRY);
                self.refresh_at = now + delay;
                if let HostingError::Limited { wait, .. } = error {
                    let until = now.checked_add(wait).unwrap_or(now + ACTIVE);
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
    }

    async fn read(&mut self, checkout: &Checkout) -> Result<(), HostingError> {
        let host = checkout.hosting().await?;
        let branch = host.branch().await?.ok_or(HostingError::NotAvailable)?;
        match &mut self.frame {
            ChangeRequestFrame::Summary {
                requests,
                host_kind,
                read_at,
                last_read_failed_at,
            } => {
                if let Some(rows) = host.refresh(&branch, &mut self.cache).await? {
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
                *requests = host.details(&branch).await?;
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
    // A completion carries only the call id. Retain just ids of active hosting commands.
    let calls = Mutex::new(LruCache::new(
        NonZeroUsize::new(128).expect("positive bound"),
    ));
    followers.follow_all(move |event| {
        if event.envelope.session_id() != session {
            return Ok(());
        }
        let payload = event.envelope.payload();
        let kind = event.envelope.event_type();
        let call = payload
            .get("toolCallId")
            .and_then(serde_json::Value::as_str);
        if kind == SessionEventType::AgentToolCallInvoked {
            if let Some(id) = call
                && let Some(command) = payload
                    .get("action")
                    .and_then(|value| value.get("subject"))
                    .and_then(serde_json::Value::as_str)
                && changes_request(command)
            {
                lock(&calls).put(id.to_owned(), ());
            }
        } else if matches!(
            kind,
            SessionEventType::WorkspacePrepared
                | SessionEventType::SessionBranchChanged
                | SessionEventType::SessionSweptToCheckout
                | SessionEventType::WorkspaceRootLost
                | SessionEventType::WorktreeBound
                | SessionEventType::RepoMountHealthChanged
        ) || (kind == SessionEventType::GitSettled
            && (payload.get("runId").is_some()
                || payload.get("cause").and_then(serde_json::Value::as_str) == Some("pushed")))
            || (matches!(
                kind,
                SessionEventType::AgentToolCallCompleted | SessionEventType::AgentToolCallFailed
            ) && call.is_some_and(|id| lock(&calls).pop(id).is_some()))
        {
            wake.notify_one();
        }
        Ok(())
    })
}
