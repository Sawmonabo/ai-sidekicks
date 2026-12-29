//! Where each notification a service's connection reads goes, decided on the reader in arrival
//! order: a frame naming a conversation to the session that holds it, the helpers a spawn item
//! names registered under its parent's session first, a frame naming none to every session on the
//! service, and the frames of a conversation a session moved off only while its commands still
//! run. A frame naming a conversation not registered yet, a start's or a fork's in flight or a
//! spawned helper's ahead of its spawn item, is held until it is, within a frame count, a byte
//! bound and a timeout. On a service terminals join, a status change, close or item end of a
//! conversation no session holds also reaches the terminal-session code, which watches the
//! conversations people typed in a terminal with no seat on them. A throwaway conversation of the
//! driver's own, a title's, a probe's or a resting session's copy, goes nowhere.
//! A config warning read during a session's own start is kept for that session's attach.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::Arc;

use serde::Deserialize;
use serde_json::Value;
use serde_json::value::RawValue;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::text::compose_sentence_case_words;
use sidekicks_platforms::ProcessRecord;
use sidekicks_provider::driver::diagnostics::OnceReportedDiagnostics;
use tokio::sync::oneshot;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use crate::app_server_protocol::{
    ACCOUNT_RATE_LIMITS_UPDATED_METHOD, COLLAB_AGENT_TOOL_CALL_ITEM_TYPE, CONFIG_WARNING_METHOD,
    ITEM_COMPLETED_METHOD, ITEM_STARTED_METHOD, SUB_AGENT_ACTIVITY_ITEM_TYPE, THREAD_CLOSED_METHOD,
    THREAD_STARTED_METHOD, THREAD_STATUS_CHANGED_METHOD, TURN_STARTED_METHOD,
};
use crate::delivery::rows::{CODEX_SPAWN_AGENT_TOOL, CODEX_SPAWNED_ACTIVITY_KIND};
use crate::event_normalizer::{CODEX_ITEM_METHOD_PREFIX, resolve_codex_frame_emission_route};
use crate::hooks::tools::CodexHookTools;
use crate::service::config_warnings::CodexConfigWarnings;
use crate::service::supervisor::CodexService;
use crate::service::supervisor::rate_limit_readings::CodexRateLimitReadings;
use crate::service::supervisor::running_turns::CodexRunningTurns;
use crate::service::threads::{CodexHeldThreadFrame, CodexThreadFrameRoute};
use crate::session::errors::CodexError;
use crate::session::inbound::{CodexNotification, CodexSessionInbound, CodexSessionInboundSender};
use crate::transport::connection::{CodexAppServerConnection, read_codex_given_text};
use crate::transport::diagnostics::CodexTransportDiagnostic;

mod registration;

// The frames of a conversation no session holds that the terminal-session code reads: a status
// change, a close, and an item's end, among them a command's.
const TERMINAL_WATCHED_METHODS: [&str; 3] = [
    THREAD_STATUS_CHANGED_METHOD,
    THREAD_CLOSED_METHOD,
    ITEM_COMPLETED_METHOD,
];

// A thread and its helpers reach the same queue and hooks. SessionId alone names only the lead.
struct AgentRoute {
    root: String,
    sender: CodexSessionInboundSender,
    hooks: Arc<CodexHookTools>,
}

/// What one service's routing keeps beside its thread index: each session's queue, the waits on a
/// conversation's unload, the config warnings and the account's rate-limit readings.
#[derive(Default)]
pub(super) struct CodexServiceRouting {
    // A new session's copy while its name, unload and any rollback are pending.
    dormant: HashSet<String>,
    // Roots and helpers created by an uncommitted registration, including replayed spawns.
    provisional: HashMap<String, String>,
    /// The queue of each session on the service.
    sessions: HashMap<SessionId, CodexSessionInboundSender>,
    agents: HashMap<String, Arc<AgentRoute>>,
    /// The waits on each conversation's `thread/closed`.
    closed_waiters: HashMap<String, Vec<oneshot::Sender<()>>>,
    /// The config warnings the service sent, and who was told each.
    pub(super) config_warnings: CodexConfigWarnings,
    /// The account's rate-limit readings.
    pub(super) rate_limits: CodexRateLimitReadings,
    /// The out-of-table methods already reported on the current reading.
    reports: OnceReportedDiagnostics,
    /// The turns running on the service.
    pub(super) running_turns: CodexRunningTurns,
}

// The members of a frame's params the routing reads: those naming its conversation, `threadId`,
// and `thread.id` on `thread/started`, and an item frame's `item`, each kept raw so one of another
// type reads as none.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct FrameConversation {
    thread_id: Option<Box<RawValue>>,
    thread: Option<StartedThread>,
    item: Option<Box<RawValue>>,
}

#[derive(Deserialize)]
struct StartedThread {
    id: Option<Box<RawValue>>,
}

// The members of an item that say whether it spawned a helper, and which: v2's `subAgentActivity`
// of kind `started` names one by `agentThreadId`, v1's `collabAgentToolCall` `spawnAgent` names
// each by `receiverThreadIds` once it completes.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct SpawnItem {
    #[serde(rename = "type")]
    item_type: Option<Box<RawValue>>,
    id: Option<Box<RawValue>>,
    kind: Option<Box<RawValue>>,
    tool: Option<Box<RawValue>>,
    agent_thread_id: Option<Box<RawValue>>,
    agent_path: Option<Box<RawValue>>,
    receiver_thread_ids: Option<Box<RawValue>>,
    prompt: Option<Box<RawValue>>,
    model: Option<Box<RawValue>>,
    reasoning_effort: Option<Box<RawValue>>,
}

/// The Codex multi-agent version whose tools spawned a helper, as its spawn item tells: v2's
/// `subAgentActivity` or v1's `spawnAgent` call.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CodexMultiAgentVersion {
    /// A move of it to the background is refused, since the daemon steers no wait of these tools.
    V1,
    /// A move of it to the background steers the app's note into its parent's waiting turn.
    V2,
}

/// A helper Codex spawned, as the spawn item on its parent's turn names it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct CodexSpawnedHelper {
    /// The helper's own conversation.
    pub(crate) thread_id: String,
    /// The multi-agent version that spawned it.
    pub(crate) multi_agent_version: CodexMultiAgentVersion,
    /// The spawn call that started it, the item's `id`.
    pub(crate) call_id: Option<String>,
    /// Its path in Codex's tree of helpers, v2's `agentPath`.
    pub(crate) provider_path: Option<String>,
    /// The ask it was spawned with: v1's `prompt`, or for v2, whose item carries no ask, the task
    /// name its `agentPath` ends in, in words (`fix_parser` reads `Fix parser`).
    pub(crate) ask: Option<String>,
    /// The spawn item model, requested in V1 or resolved at launch in V2.
    pub(crate) model: Option<String>,
    /// The spawn item effort, with the same provenance as the model.
    pub(crate) reasoning_effort: Option<String>,
}

/// The conversation a frame names and the helpers its spawn item names, read in one parse.
pub(crate) struct CodexFrameThreads {
    /// The conversation the frame names, `None` when it names none as non-blank text.
    pub(crate) thread_id: Option<String>,
    /// The helpers a spawn item names: one for v2's `subAgentActivity` of kind `started` on
    /// `item/started` or `item/completed`, one per receiver for v1's completed `spawnAgent`.
    pub(crate) spawned_helpers: Vec<CodexSpawnedHelper>,
}

/// Whether a frame belongs to one session or every session on the service.
enum FrameAudience {
    /// The sessions the routing found.
    Sessions(Vec<SessionId>),
    /// No session.
    Nobody,
}

/// The conversation a frame names: `thread.id` on `thread/started`, `threadId` otherwise; `None`
/// when it names none as non-empty text.
pub(crate) fn read_codex_frame_thread_id(method: &str, params: &RawValue) -> Option<String> {
    frame_thread_id(method, read_frame_conversation(params)?)
}

/// The conversation an ask names: its `threadId`.
pub(crate) fn read_codex_ask_thread_id(params: &RawValue) -> Option<String> {
    read_frame_conversation(params)?
        .thread_id
        .as_deref()
        .and_then(read_codex_given_text)
}

/// The conversation a frame names and the helpers its spawn item names; the item is read only on
/// `item/started` and `item/completed`.
pub(crate) fn read_codex_frame_threads(method: &str, params: &RawValue) -> CodexFrameThreads {
    let Some(mut conversation) = read_frame_conversation(params) else {
        return CodexFrameThreads {
            thread_id: None,
            spawned_helpers: Vec::new(),
        };
    };
    let item = conversation.item.take();
    let spawned_helpers = match item {
        Some(item) if method == ITEM_STARTED_METHOD || method == ITEM_COMPLETED_METHOD => {
            read_spawned_helpers(method == ITEM_COMPLETED_METHOD, &item)
        }
        Some(_) | None => Vec::new(),
    };
    CodexFrameThreads {
        thread_id: frame_thread_id(method, conversation),
        spawned_helpers,
    }
}

impl CodexServiceRouting {
    /// Starts a connection to `process`: a redial of the process the reading is of keeps its
    /// reports and config warnings, and any other begins them again.
    pub(super) fn start_connection(&mut self, process: Option<ProcessRecord>) {
        if self.config_warnings.start_connection(process) {
            self.reports = OnceReportedDiagnostics::default();
        }
    }

    /// Sends a session's frames to `sender` from now on.
    pub(super) fn attach(&mut self, sender: CodexSessionInboundSender) {
        self.sessions.insert(sender.session_id(), sender);
    }

    /// Stops sending a session its frames, keeping the warnings it was told for its next attach;
    /// answers whether it was attached.
    pub(super) fn detach(&mut self, sender: &CodexSessionInboundSender) -> bool {
        let session = sender.session_id();
        if self
            .session(&session)
            .is_some_and(|entry| entry.same_receiver(sender))
        {
            self.sessions.remove(&session);
            return true;
        }
        false
    }

    /// The queue of one session, when it is attached.
    pub(super) fn session(&self, session_id: &SessionId) -> Option<&CodexSessionInboundSender> {
        self.sessions.get(session_id)
    }

    /// The queue of every session attached.
    pub(super) fn attached(&self) -> Vec<CodexSessionInboundSender> {
        self.sessions.values().cloned().collect()
    }

    /// Whether any lead or agent still has a conversation attached here.
    pub(super) fn is_empty(&self) -> bool {
        self.sessions.is_empty() && self.agents.is_empty()
    }

    /// Resolve a helper or root to its owning conversation's queue.
    pub(super) fn sender(
        &self,
        session_id: &SessionId,
        thread_id: Option<&str>,
    ) -> Option<&CodexSessionInboundSender> {
        match thread_id.and_then(|thread| self.agents.get(thread)) {
            Some(route) => Some(&route.sender),
            None => self.session(session_id),
        }
    }

    /// Waits on `thread_id`'s unload.
    pub(super) fn wait_for_closed(&mut self, thread_id: String) -> oneshot::Receiver<()> {
        let (closed, receiver) = oneshot::channel();
        let waiters = self.closed_waiters.entry(thread_id).or_default();
        waiters.retain(|waiter| !waiter.is_closed());
        waiters.push(closed);
        receiver
    }

    /// Ends one conversation or the entire process, including its request hooks.
    pub(super) fn settle_closed(&mut self, thread_id: Option<&str>) {
        self.running_turns.end(thread_id);
        self.release_waiters(thread_id);
    }

    /// A closed connection releases its waits. The process and request hooks may survive.
    pub(super) fn release_waiters(&mut self, thread_id: Option<&str>) {
        let waiters: Vec<oneshot::Sender<()>> = match thread_id {
            Some(thread_id) => self.closed_waiters.remove(thread_id).unwrap_or_default(),
            None => self
                .closed_waiters
                .drain()
                .flat_map(|(_, waiters)| waiters)
                .collect(),
        };
        for waiter in waiters {
            // A wait no one holds any more needs no answer.
            let _unheard = waiter.send(());
        }
    }
}

impl CodexService {
    fn register_agent_on(
        &self,
        routing: &mut CodexServiceRouting,
        thread_id: String,
        sender: CodexSessionInboundSender,
        hooks: Arc<CodexHookTools>,
    ) {
        let session_id = sender.session_id();
        let warnings = self.lock_threads().take_start_warnings(session_id);
        routing.agents.insert(
            thread_id.clone(),
            Arc::new(AgentRoute {
                root: thread_id.clone(),
                sender,
                hooks,
            }),
        );
        for warning in warnings {
            push_frame(
                routing,
                &session_id,
                Some(&thread_id),
                CodexNotification::without_limit(CONFIG_WARNING_METHOD.to_owned(), warning),
            );
        }
        self.register_routed_thread(routing, thread_id, session_id);
    }

    /// Every attached agent once, even while a fork holds both roots.
    pub(crate) fn attached_agents(&self) -> Vec<CodexSessionInboundSender> {
        let routing = self.lock_routing();
        let mut agents: Vec<CodexSessionInboundSender> = Vec::new();
        for (id, route) in &routing.agents {
            if *id == route.root && !agents.iter().any(|s| s.same_receiver(&route.sender)) {
                agents.push(route.sender.clone());
            }
        }
        agents
    }

    /// A helper follows the hooks of the conversation that spawned it.
    pub(crate) fn agent_hooks(&self, thread_id: &str) -> Option<Arc<CodexHookTools>> {
        self.lock_routing()
            .agents
            .get(thread_id)
            .map(|route| Arc::clone(&route.hooks))
    }

    /// The agent conversation to charge for a response, including a helper's.
    pub(crate) fn agent_root(&self, thread_id: &str) -> Option<String> {
        self.lock_routing()
            .agents
            .get(thread_id)
            .map(|route| route.root.clone())
    }

    /// Queues a thread's ask or withdrawal on its own conversation, never a sibling's.
    pub(crate) fn push_thread_item(
        &self,
        session_id: &SessionId,
        thread_id: &str,
        item: CodexSessionInbound,
    ) -> Result<(), Box<CodexSessionInbound>> {
        let routing = self.lock_routing();
        if self.lock_threads().session_for(thread_id) != Some(session_id) {
            return Err(Box::new(item));
        }
        match routing.sender(session_id, Some(thread_id)) {
            Some(sender) => sender.push(item),
            None => Err(Box::new(item)),
        }
    }

    /// The session holding `thread_id` on this service, `None` where none does.
    pub(crate) fn session_of_thread(&self, thread_id: &str) -> Option<SessionId> {
        self.lock_threads().session_for(thread_id).copied()
    }

    /// The session holding `thread_id` on this service, waiting while none does yet for the
    /// registration a start, a fork or a helper's spawn item makes; `None` once `token` is
    /// canceled first.
    pub(crate) async fn await_session_of_thread(
        &self,
        thread_id: &str,
        token: &CancellationToken,
    ) -> Option<SessionId> {
        let mut registrations = {
            let threads = self.lock_threads();
            if let Some(session_id) = threads.session_for(thread_id) {
                return Some(*session_id);
            }
            // Subscribed under the same lock as the look, so no registration falls between them.
            threads.watch_registrations()
        };
        loop {
            tokio::select! {
                biased;
                () = token.cancelled() => return None,
                changed = registrations.changed() => {
                    changed.expect("the table's sender lives as long as the service waited on");
                }
            }
            if let Some(session_id) = self.session_of_thread(thread_id) {
                return Some(session_id);
            }
        }
    }

    /// The session `thread_id` was bound to when this service released it; `None` for a thread
    /// the service holds now, never held or forgot.
    pub(crate) fn former_session_of_thread(&self, thread_id: &str) -> Option<SessionId> {
        self.lock_threads().former_session_for(thread_id)
    }

    /// Routes one notification the connection `dial` read: called on its reader, so every
    /// decision here is made in arrival order and nothing awaits.
    pub(super) fn route(self: &Arc<Self>, dial: u64, method: &str, params: Box<RawValue>) {
        if !self.is_routed_dial(dial) {
            return;
        }
        let CodexFrameThreads {
            thread_id,
            spawned_helpers,
        } = read_codex_frame_threads(method, &params);
        let usage;
        let (audience, has_rate_limits_changed) = {
            let mut routing = self.lock_routing();
            // Reading the thread ids can span a redial. Never apply an old frame to
            // the replacement connection's requests or effective provider.
            if !self.is_routed_dial(dial) {
                return;
            }
            if let Some(thread) = thread_id.as_deref() {
                if matches!(method, THREAD_STARTED_METHOD | TURN_STARTED_METHOD) {
                    routing.rate_limits.threads.loaded(thread);
                }
                routing
                    .running_turns
                    .observe_key(self, dial, thread, method, &params);
            }
            usage = routing.rate_limits.usage_at_receipt(
                self,
                dial,
                method,
                thread_id.as_deref(),
                &params,
            );
            routing.running_turns.observe(method, &params);
            // Only reported here, once per connection, when the method is outside the table; the
            // session's frame handler reads the route itself.
            let _route = resolve_codex_frame_emission_route(
                method,
                self.provider_account_id(),
                &mut routing.reports,
            );
            // Sent once Codex unloads the conversation, which another service may then take.
            if method == THREAD_CLOSED_METHOD
                && let Some(thread_id) = &thread_id
            {
                routing.settle_closed(Some(thread_id));
            }
            match &thread_id {
                None => self.route_unthreaded(&mut routing, method, &params),
                Some(_) => (FrameAudience::Nobody, false),
            }
        };
        if has_rate_limits_changed {
            self.dependencies.events.rate_limits_observed(self);
        }
        // Codex sends every client each unload, so a conversation of the person's ending in their
        // terminal may leave a joined service free.
        if method == THREAD_CLOSED_METHOD {
            if let Some(thread) = thread_id.as_deref() {
                self.check_quota_threads(dial, Some(thread));
            }
            self.last_conversation_closed();
        }
        if let FrameAudience::Sessions(sessions) = audience {
            for session_id in sessions {
                self.deliver(&session_id, method, &params);
            }
            return;
        }
        let Some(thread_id) = thread_id else {
            return;
        };
        if self.lock_threads().take_own_frame(method, &thread_id) {
            return;
        }
        // Held as any other after, since a helper's frame can come ahead of its spawn item; a
        // conversation the last terminal listing named is a terminal's, so its frame is taken.
        if TERMINAL_WATCHED_METHODS.contains(&method)
            && !self.kind().uses_app_settings()
            && self.session_of_thread(&thread_id).is_none()
        {
            let is_remembered = self.terminal_conversations().remembers(&thread_id);
            self.watch_terminal_frame(method, &params, &thread_id);
            if is_remembered {
                return;
            }
        }
        let frame = CodexHeldThreadFrame {
            notification: CodexNotification {
                method: method.to_owned(),
                params,
                usage,
            },
            thread_id,
        };
        // Looked up and queued under the routing lock, which a let-go holds while it forgets the
        // conversation and tells its session, so no frame looked up first is queued after.
        let mut routing = self.lock_routing();
        let route = self.lock_threads().route_or_hold(frame, Instant::now());
        let pushed_out = match route {
            CodexThreadFrameRoute::Session(session_id, frame) => {
                let held = self.register_spawned_helpers(
                    &mut routing,
                    session_id,
                    &frame.thread_id,
                    spawned_helpers,
                );
                self.deliver_thread_frame(&routing, &session_id, frame);
                self.replay_frames(&mut routing, held, session_id);
                return;
            }
            CodexThreadFrameRoute::Held(pushed_out) => pushed_out,
        };
        drop(routing);
        for frame in pushed_out {
            CodexTransportDiagnostic::PendingThreadFrameDropped {
                method: frame.notification.method,
                thread_id: frame.thread_id,
            }
            .report();
        }
    }

    // A frame naming no conversation: a config warning to the sessions not told it yet, a rate
    // limit read into the account's readings, and every frame to every session on the service;
    // answers whether the readings changed.
    fn route_unthreaded(
        &self,
        routing: &mut CodexServiceRouting,
        method: &str,
        params: &RawValue,
    ) -> (FrameAudience, bool) {
        if method == CONFIG_WARNING_METHOD {
            // A start's own reading goes to the starting session alone, once it attaches, and is
            // not the service's; starts are sent one at a time, as the frame names none.
            if self.lock_threads().record_start_warning(params) {
                return (FrameAudience::Nobody, false);
            }
            // Every attached session, a conversation registered on it or not, but only those not
            // told it already, so a reconnect repeats nothing.
            let attached: Vec<SessionId> = routing.sessions.keys().copied().collect();
            return (
                FrameAudience::Sessions(
                    routing
                        .config_warnings
                        .record_warning(params.to_owned(), &attached),
                ),
                false,
            );
        }
        let sessions = self.lock_threads().sessions();
        let mut has_rate_limits_changed = false;
        if method == ACCOUNT_RATE_LIMITS_UPDATED_METHOD {
            match serde_json::from_str::<Value>(params.get()) {
                Ok(update) => {
                    has_rate_limits_changed = routing.rate_limits.merge_update(self, &update);
                }
                Err(_unreadable) => {
                    routing.rate_limits.forget_attempt();
                    return (FrameAudience::Nobody, false);
                }
            }
        }
        (FrameAudience::Sessions(sessions), has_rate_limits_changed)
    }

    // A spawned helper's conversation belongs to the session of the parent whose turn spawned it,
    // registered before the spawn item itself is delivered. Queue the spawn before any held
    // descendant so the session can bind each run beneath its actual parent.
    fn register_spawned_helpers(
        &self,
        routing: &mut CodexServiceRouting,
        session_id: SessionId,
        parent_thread_id: &str,
        spawned_helpers: Vec<CodexSpawnedHelper>,
    ) -> Vec<CodexHeldThreadFrame> {
        spawned_helpers
            .into_iter()
            .flat_map(|helper| {
                self.register_helper_frames(routing, parent_thread_id, helper.thread_id, session_id)
            })
            .collect()
    }

    /// Reserve a helper on its parent's queue, returning the original dial only for a new
    /// subscription. Refuse a stale connection, missing parent or another actor's route.
    pub(crate) fn reserve_restored_helper(
        &self,
        sender: &CodexSessionInboundSender,
        parent: &str,
        child: &str,
        expected: &CodexAppServerConnection,
    ) -> Result<Option<Arc<CodexAppServerConnection>>, CodexError> {
        let session_id = sender.session_id();
        let mut routing = self.lock_routing();
        let connection = self
            .lock_live()
            .connection
            .as_ref()
            .filter(|live| std::ptr::eq(live.as_ref(), expected) && !live.is_closed())
            .cloned()
            .ok_or_else(|| CodexError::Transport {
                detail: "The Codex connection changed.".to_owned(),
                cause: None,
            })?;
        let threads = self.lock_threads();
        let held = threads.session_for(child);
        if parent == child
            || routing.dormant.contains(child)
            || threads.session_for(parent) != Some(&session_id)
            || routing
                .sender(&session_id, Some(parent))
                .is_none_or(|owner| !owner.same_receiver(sender))
            || held.is_some_and(|owner| {
                *owner != session_id
                    || routing
                        .sender(&session_id, Some(child))
                        .is_none_or(|owner| !owner.same_receiver(sender))
                    || routing.agents.get(child).map(|route| &route.root)
                        != routing.agents.get(parent).map(|route| &route.root)
            })
        {
            return Err(CodexError::Transport {
                detail: "The helper does not belong to this conversation.".to_owned(),
                cause: None,
            });
        }
        if held.is_some() {
            return Ok(None);
        }
        drop(threads);
        // A queued spawn can register descendants as soon as the helper's frames replay.
        routing
            .provisional
            .insert(child.to_owned(), child.to_owned());
        self.route_helper(&mut routing, parent, child.to_owned(), session_id);
        Ok(Some(connection))
    }

    fn route_helper(
        &self,
        routing: &mut CodexServiceRouting,
        parent: &str,
        child: String,
        session_id: SessionId,
    ) {
        let held = self.register_helper_frames(routing, parent, child, session_id);
        self.replay_frames(routing, held, session_id);
    }

    fn register_helper_frames(
        &self,
        routing: &mut CodexServiceRouting,
        parent: &str,
        child: String,
        session_id: SessionId,
    ) -> Vec<CodexHeldThreadFrame> {
        let mut threads = self.lock_threads();
        if routing.dormant.contains(&child) || threads.session_for(&child).is_some() {
            return Vec::new();
        }
        if let Some(agent) = routing.agents.get(parent).cloned() {
            routing.agents.insert(child.clone(), agent);
        }
        if let Some(root) = routing.provisional.get(parent).cloned() {
            routing.provisional.insert(child.clone(), root);
        }
        routing.rate_limits.threads.loaded(&child);
        threads.register(child, session_id)
    }

    /// Records a conversation as a session's and queues the frames held for it, in order, under
    /// the caller's `routing` lock, so no frame the reader routes meanwhile comes between them.
    pub(super) fn register_routed_thread(
        &self,
        routing: &mut CodexServiceRouting,
        thread_id: String,
        session_id: SessionId,
    ) {
        routing.rate_limits.threads.loaded(&thread_id);
        let held = self.lock_threads().register(thread_id, session_id);
        self.replay_frames(routing, held, session_id);
    }

    fn replay_frames(
        &self,
        routing: &mut CodexServiceRouting,
        held: Vec<CodexHeldThreadFrame>,
        session_id: SessionId,
    ) {
        // A spawn can itself precede the parent's registration. Drain only the bounded
        // frames already held, registering each descendant before delivering its frames.
        let mut pending = VecDeque::from(held);
        while let Some(frame) = pending.pop_front() {
            let threads =
                read_codex_frame_threads(&frame.notification.method, &frame.notification.params);
            let children = self.register_spawned_helpers(
                routing,
                session_id,
                &frame.thread_id,
                threads.spawned_helpers,
            );
            for child in children.into_iter().rev() {
                pending.push_front(child);
            }
            self.deliver_thread_frame(routing, &session_id, frame);
        }
    }

    // A frame of a conversation a session holds, queued under the caller's `routing` lock. One
    // the session moved off reaches it only through the rows of the commands it still runs.
    fn deliver_thread_frame(
        &self,
        routing: &CodexServiceRouting,
        session_id: &SessionId,
        frame: CodexHeldThreadFrame,
    ) {
        let CodexHeldThreadFrame {
            notification: frame,
            thread_id,
        } = frame;
        if let Some(sender) = self.dependencies().release.observe_frame(
            self.id(),
            &thread_id,
            &frame.method,
            &frame.params,
        ) {
            if frame.method.starts_with(CODEX_ITEM_METHOD_PREFIX) {
                let _unheard = sender.push(CodexSessionInbound::Frame(frame));
            }
            return;
        }
        push_frame(routing, session_id, Some(&thread_id), frame);
    }

    // A frame naming no conversation, copied to one session.
    fn deliver(&self, session_id: &SessionId, method: &str, params: &RawValue) {
        push_frame(
            &self.lock_routing(),
            session_id,
            None,
            CodexNotification::without_limit(method.to_owned(), params.to_owned()),
        );
    }
}

fn read_frame_conversation(params: &RawValue) -> Option<FrameConversation> {
    crate::transport::connection::read_codex_object(params.get())
}

// The conversation a read frame names.
fn frame_thread_id(method: &str, conversation: FrameConversation) -> Option<String> {
    if method == THREAD_STARTED_METHOD {
        return conversation
            .thread?
            .id
            .as_deref()
            .and_then(read_codex_given_text);
    }
    conversation
        .thread_id
        .as_deref()
        .and_then(read_codex_given_text)
}

/// The helpers a spawn item names. V1 only names receivers at completion.
pub(crate) fn read_spawned_helpers(is_completed: bool, item: &RawValue) -> Vec<CodexSpawnedHelper> {
    let Some(item) = crate::transport::connection::read_codex_object::<SpawnItem>(item.get())
    else {
        return Vec::new();
    };
    let call_id = item.id.as_deref().and_then(read_codex_given_text);
    let model = item.model.as_deref().and_then(read_codex_given_text);
    let reasoning_effort = item
        .reasoning_effort
        .as_deref()
        .and_then(read_codex_given_text);
    match item
        .item_type
        .as_deref()
        .and_then(read_codex_given_text)
        .as_deref()
    {
        Some(SUB_AGENT_ACTIVITY_ITEM_TYPE)
            if item
                .kind
                .as_deref()
                .and_then(read_codex_given_text)
                .as_deref()
                == Some(CODEX_SPAWNED_ACTIVITY_KIND) =>
        {
            item.agent_thread_id
                .as_deref()
                .and_then(read_codex_given_text)
                .map(|thread_id| {
                    let provider_path = item.agent_path.as_deref().and_then(read_codex_given_text);
                    // The item carries no ask, so the head reads the task name instead.
                    let ask = provider_path.as_deref().map(word_task_name);
                    CodexSpawnedHelper {
                        thread_id,
                        multi_agent_version: CodexMultiAgentVersion::V2,
                        call_id,
                        provider_path,
                        ask,
                        model,
                        reasoning_effort,
                    }
                })
                .into_iter()
                .collect()
        }
        Some(COLLAB_AGENT_TOOL_CALL_ITEM_TYPE)
            if is_completed
                && item
                    .tool
                    .as_deref()
                    .and_then(read_codex_given_text)
                    .as_deref()
                    == Some(CODEX_SPAWN_AGENT_TOOL) =>
        {
            let receivers = item
                .receiver_thread_ids
                .and_then(|ids| serde_json::from_str::<Vec<Box<RawValue>>>(ids.get()).ok())
                .unwrap_or_default();
            let ask = item.prompt.as_deref().and_then(read_codex_given_text);
            receivers
                .iter()
                .filter_map(|receiver| read_codex_given_text(receiver))
                .map(|thread_id| CodexSpawnedHelper {
                    thread_id,
                    multi_agent_version: CodexMultiAgentVersion::V1,
                    call_id: call_id.clone(),
                    provider_path: None,
                    ask: ask.clone(),
                    model: model.clone(),
                    reasoning_effort: reasoning_effort.clone(),
                })
                .collect()
        }
        Some(_) | None => Vec::new(),
    }
}

// The task name a helper's path ends in, as words: `/root/fix_parser` reads `Fix parser`.
fn word_task_name(provider_path: &str) -> String {
    let task_name = provider_path
        .rsplit('/')
        .find(|segment| !segment.trim().is_empty())
        .unwrap_or(provider_path);
    compose_sentence_case_words(task_name)
}

// Queues a frame for one session under `routing`, the frame dropped when the session is not
// attached.
fn push_frame(
    routing: &CodexServiceRouting,
    session_id: &SessionId,
    thread_id: Option<&str>,
    frame: CodexNotification,
) {
    let Some(session) = routing.sender(session_id, thread_id) else {
        return;
    };
    if session.push(CodexSessionInbound::Frame(frame)).is_err() {
        tracing::debug!(
            session_id = %session_id,
            "a Codex frame reached a session whose task has ended"
        );
    }
}
