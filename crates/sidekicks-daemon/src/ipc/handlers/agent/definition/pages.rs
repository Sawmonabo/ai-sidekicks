//! A watch pins one registry revision until drained. A one-shot subscription
//! admits one call before work starts, even when that call ultimately fails.

use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex};

use futures::FutureExt as _;
use futures::future::BoxFuture;
use garde::Validate as _;
use sidekicks_agent::errors::AgentDefinitionRefusal;
use sidekicks_contracts::agent::definition::pages::{
    AgentDefinitionItem, AgentDefinitionPageRequest, AgentDefinitionPageResponse,
    AgentDefinitionReceipt, AgentDefinitionSubscribeRequest,
};
use sidekicks_contracts::agent::definition::requests::{
    AgentDefinitionCreateResponse, AgentDefinitionImportResponse, AgentDefinitionUpdateResponse,
    SkippedImportFile,
};
use sidekicks_contracts::agent::definition::{AgentDefinitionId, AgentDefinitionListEntry};
use sidekicks_contracts::agent::methods::{AgentDefinitionPage, AgentDefinitionSubscribe};
use sidekicks_contracts::event::registry::SessionEventType;
use sidekicks_contracts::jsonrpc::page::PAGE_MAX_BYTES;
use sidekicks_contracts::jsonrpc::streaming::{SubscribeAcknowledgmentResponse, SubscriptionId};
use sidekicks_contracts::wire::attachment::Bytes;
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_ipc::domain_error::DomainError;
use sidekicks_ipc::redaction::RedactedError;
use sidekicks_ipc::registry::{
    HandlerContext, HandlerError, MethodRegistryBuilder, RegistrationError, TransportId,
};
use sidekicks_ipc::stream::feed::{Feed, SendGate};
use sidekicks_std::mutex_lock::lock;
use sidekicks_store::events::session::followers::FollowerAttachment;
use sidekicks_store::events::session::pending::PendingSessions;
use tokio::sync::{Notify, watch};
use tokio_util::sync::CancellationToken;

use super::DefinitionMethods;

type Key = (TransportId, SubscriptionId);
type Entries = Arc<Vec<AgentDefinitionListEntry>>;
type LastUses = Arc<[(AgentDefinitionId, WireInstant)]>;

/// Live subscriptions on their original authenticated connections.
#[derive(Default)]
pub(super) struct Subscriptions(Mutex<HashMap<Key, Arc<Delivery>>>);

/// A single claimed result or the active revision of a watch.
pub(super) struct Delivery {
    id: SubscriptionId,
    state: Mutex<State>,
    drained: Notify,
}

enum State {
    Available,
    Reserved(CancellationToken),
    Reading(Box<Cursor>),
    Spent,
}

struct Subscription {
    key: Key,
    subscriptions: Arc<Subscriptions>,
    delivery: Arc<Delivery>,
    methods: Arc<DefinitionMethods>,
    changes: Option<Changes>,
    sequence: SafeInt<0>,
}

// Only a live watch listens for usage changes. Keep each input attached while
// the recipient is draining a page, then read all facts in the next snapshot.
struct Changes {
    entries: watch::Receiver<Entries>,
    workflows: watch::Receiver<()>,
    pending: Arc<PendingSessions>,
    _attachment: FollowerAttachment,
    last: Option<LastUses>,
}

impl Changes {
    fn follow(methods: &DefinitionMethods) -> Self {
        let mut entries = methods.registry.subscribe();
        entries.mark_changed();
        let mut workflows = methods.workflow_changes.clone();
        workflows.mark_unchanged();
        let pending = Arc::new(PendingSessions::default());
        let starts = Arc::clone(&pending);
        let attachment = methods.followers.follow_all(move |event| {
            if event.envelope.event_type() == SessionEventType::AgentRunQueued
                && !event.envelope.payload().contains_key("providerChild")
            {
                starts.add(event.envelope.session_id());
            }
            Ok(())
        });
        Self {
            entries,
            workflows,
            pending,
            _attachment: attachment,
            last: None,
        }
    }

    async fn next(
        &mut self,
        methods: &Arc<DefinitionMethods>,
        gate: &dyn SendGate,
    ) -> Result<Option<Snapshot>, HandlerError> {
        loop {
            let changed = tokio::select! {
                biased;
                result = self.entries.changed() => {
                    if result.is_err() { return Ok(None); }
                    None
                }
                Ok(()) = self.workflows.changed() => None,
                sessions = self.pending.take() => Some(sessions),
            };
            if gate.ready().await.is_err() {
                return Ok(None);
            }
            let only_runs = changed.is_some();
            if let Some(sessions) = changed
                && !methods.uses_definitions(sessions).await
            {
                continue;
            }
            // Leave any newer registry edit pending when only a run woke the watch.
            let entries = if only_runs {
                self.entries.borrow().clone()
            } else {
                self.workflows.mark_unchanged();
                self.entries.borrow_and_update().clone()
            };
            let snapshot = methods.list(entries).await?;
            // A general lead may share a session with a saved helper.
            if only_runs && snapshot.last == self.last {
                continue;
            }
            self.last.clone_from(&snapshot.last);
            return Ok(Some(snapshot));
        }
    }
}

/// The service's result, kept in its original order without encoding the whole library.
#[derive(Default)]
pub(super) struct Snapshot {
    /// Rows in the service's presentation order.
    pub(super) entries: Entries,
    /// Workflow counts when their store could be read.
    pub(super) usage: Option<BTreeMap<AgentDefinitionId, SafeInt<0>>>,
    /// Use times when the run history could be read.
    pub(super) last: Option<LastUses>,
    /// Files omitted by this import, in order.
    pub(super) skipped: std::vec::IntoIter<SkippedImportFile>,
}

struct Cursor {
    sequence: SafeInt<0>,
    offset: u64,
    snapshot: Snapshot,
    entry: usize,
    line: Vec<u8>,
    position: usize,
}

impl Subscriptions {
    /// Install the subscription and page handlers, propagating registration failures.
    pub(super) fn register(
        builder: &mut MethodRegistryBuilder,
        methods: &Arc<DefinitionMethods>,
    ) -> Result<Arc<Self>, RegistrationError> {
        let subscriptions = Arc::new(Self::default());
        let opens = Arc::clone(&subscriptions);
        let methods = Arc::clone(methods);
        builder.register_subscription::<AgentDefinitionSubscribe, _>(
            move |request, context, subscription_id| {
                let key = (context.transport_id, subscription_id);
                let (changes, state) = match request {
                    AgentDefinitionSubscribeRequest::Watch {} => {
                        (Some(Changes::follow(&methods)), State::Spent)
                    }
                    AgentDefinitionSubscribeRequest::Delivery {} => (None, State::Available),
                };
                let delivery = Arc::new(Delivery {
                    id: subscription_id,
                    state: Mutex::new(state),
                    drained: Notify::new(),
                });
                lock(&opens.0).insert(key, Arc::clone(&delivery));
                let feed: Box<dyn Feed<Emission = AgentDefinitionReceipt>> =
                    Box::new(Subscription {
                        key,
                        subscriptions: Arc::clone(&opens),
                        delivery,
                        methods: Arc::clone(&methods),
                        changes,
                        sequence: SafeInt::ZERO,
                    });
                async move { Ok((SubscribeAcknowledgmentResponse { subscription_id }, feed)) }
                    .boxed()
            },
        )?;
        let pages = Arc::clone(&subscriptions);
        builder.register::<AgentDefinitionPage, _>(move |request, context| {
            let key = (context.transport_id, request.subscription_id);
            let delivery = lock(&pages.0).get(&key).cloned();
            async move {
                let delivery = delivery.ok_or_else(unavailable)?;
                tokio::task::spawn_blocking(move || delivery.page(request))
                    .await
                    .map_err(|error| HandlerError::Internal(error.into()))?
            }
            .boxed()
        })?;
        Ok(subscriptions)
    }

    /// Claim this call's output or refuse a foreign, closed or already claimed subscription.
    pub(super) fn reserve(
        &self,
        context: &HandlerContext,
        id: SubscriptionId,
    ) -> Result<Arc<Delivery>, HandlerError> {
        let subscriptions = lock(&self.0);
        let delivery = subscriptions
            .get(&(context.transport_id, id))
            .ok_or_else(unavailable)?;
        let mut state = lock(&delivery.state);
        if !matches!(*state, State::Available) {
            return Err(unavailable().into());
        }
        *state = State::Reserved(context.cancellation.clone());
        Ok(Arc::clone(delivery))
    }
}

impl Feed for Subscription {
    type Emission = AgentDefinitionReceipt;

    fn next<'a>(
        &'a mut self,
        gate: &'a dyn SendGate,
    ) -> BoxFuture<'a, Result<Option<Self::Emission>, HandlerError>> {
        async move {
            let Some(changes) = &mut self.changes else {
                return std::future::pending().await;
            };
            if self.sequence != SafeInt::ZERO {
                self.delivery.drained.notified().await;
            }
            let Some(snapshot) = changes.next(&self.methods, gate).await? else {
                return Ok(None);
            };
            let sequence = self.sequence;
            self.sequence = SafeInt::new(sequence.get() + 1).ok_or_else(unavailable)?;
            Ok(Some(self.delivery.pin(snapshot, sequence)))
        }
        .boxed()
    }
}

impl Drop for Subscription {
    fn drop(&mut self) {
        lock(&self.subscriptions.0).remove(&self.key);
        if let State::Reserved(stop) = &*lock(&self.delivery.state) {
            stop.cancel();
        }
    }
}

impl Delivery {
    /// Form the receipt even if the subscriber disconnected during commit.
    pub(super) fn complete(&self, snapshot: impl Into<Snapshot>) -> AgentDefinitionReceipt {
        self.pin(snapshot.into(), SafeInt::ZERO)
    }

    fn pin(&self, snapshot: Snapshot, sequence: SafeInt<0>) -> AgentDefinitionReceipt {
        let item_count = snapshot.entries.len()
            + snapshot.skipped.len()
            + snapshot.usage.as_ref().map_or(0, BTreeMap::len)
            + snapshot.last.as_ref().map_or(0, |last| last.len());
        let receipt = AgentDefinitionReceipt {
            subscription_id: self.id,
            sequence,
            item_count: SafeInt::from_usize(item_count),
            workflow_usage: snapshot.usage.is_some(),
            last_used_at: snapshot.last.is_some(),
        };
        if item_count == 0 {
            *lock(&self.state) = State::Spent;
            self.drained.notify_one();
        } else {
            *lock(&self.state) = State::Reading(Box::new(Cursor {
                sequence,
                offset: 0,
                snapshot,
                entry: 0,
                line: Vec::new(),
                position: 0,
            }));
        }
        receipt
    }

    fn page(
        &self,
        request: AgentDefinitionPageRequest,
    ) -> Result<AgentDefinitionPageResponse, HandlerError> {
        // Taking the cursor makes concurrent requests fail without holding a shared
        // lock during serialization. A failed page never replays an earlier selection.
        let mut cursor = {
            let mut state = lock(&self.state);
            if !matches!(&*state, State::Reading(cursor)
                if cursor.sequence == request.sequence && cursor.offset == request.offset.get())
            {
                return Err(unavailable().into());
            }
            let State::Reading(cursor) = std::mem::replace(&mut *state, State::Spent) else {
                return Err(unavailable().into());
            };
            cursor
        };
        let page = cursor.next_page()?;
        if page.more {
            *lock(&self.state) = State::Reading(cursor);
        } else {
            self.drained.notify_one();
        }
        Ok(page)
    }
}

impl From<AgentDefinitionCreateResponse> for Snapshot {
    fn from(value: AgentDefinitionCreateResponse) -> Self {
        Self {
            entries: Arc::new(vec![value.definition]),
            ..Self::default()
        }
    }
}

impl From<AgentDefinitionUpdateResponse> for Snapshot {
    fn from(value: AgentDefinitionUpdateResponse) -> Self {
        Self {
            entries: Arc::new(vec![value.definition]),
            ..Self::default()
        }
    }
}

impl From<AgentDefinitionImportResponse> for Snapshot {
    fn from(value: AgentDefinitionImportResponse) -> Self {
        Self {
            entries: Arc::new(value.definitions),
            skipped: value.skipped.into_iter(),
            ..Self::default()
        }
    }
}

impl Cursor {
    fn next_item(&mut self) -> Option<AgentDefinitionItem> {
        let snapshot = &mut self.snapshot;
        if let Some(definition) = snapshot.entries.get(self.entry) {
            self.entry += 1;
            return Some(AgentDefinitionItem::Definition {
                definition: Box::new(definition.clone()),
            });
        }
        if let Some(file) = snapshot.skipped.next() {
            return Some(AgentDefinitionItem::Skipped { file });
        }
        if let Some((definition_id, count)) = snapshot.usage.as_mut().and_then(BTreeMap::pop_first)
        {
            return Some(AgentDefinitionItem::WorkflowUsage {
                definition_id,
                count,
            });
        }
        let (definition_id, at) = snapshot
            .last
            .as_ref()?
            .get(self.entry - snapshot.entries.len())?;
        self.entry += 1;
        Some(AgentDefinitionItem::LastUsedAt {
            definition_id: *definition_id,
            at: at.clone(),
        })
    }

    fn next_page(&mut self) -> Result<AgentDefinitionPageResponse, HandlerError> {
        let mut data = Vec::new();
        loop {
            if self.position == self.line.len() {
                let Some(item) = self.next_item() else {
                    break;
                };
                // The gateway checks the page itself. Keep its usual result validation
                // for the logical records carried inside the byte attachment as well.
                item.validate()
                    .map_err(|report| unavailable().with_source(RedactedError::new(&report)))?;
                self.line.clear();
                self.position = 0;
                serde_json::to_writer(&mut self.line, &item)
                    .map_err(|error| HandlerError::Internal(error.into()))?;
                self.line.push(b'\n');
            }
            let available = PAGE_MAX_BYTES - data.len();
            if available == 0 {
                break;
            }
            let end = self.line.len().min(self.position + available);
            data.extend_from_slice(&self.line[self.position..end]);
            self.position = end;
        }
        self.offset += data.len() as u64;
        Ok(AgentDefinitionPageResponse {
            data: Bytes::new(data.into()).ok_or_else(unavailable)?,
            more: self.position < self.line.len(),
        })
    }
}

fn unavailable() -> DomainError {
    let reason = AgentDefinitionRefusal::Unreadable;
    DomainError::new(reason.to_string(), reason.code())
}
