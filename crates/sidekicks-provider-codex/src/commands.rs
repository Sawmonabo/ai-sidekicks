//! The Codex driver's provider commands: the reader that turns a `skills/list` reply into command
//! entries and the file each skill loads from, the per-session listing, read once per live session
//! and discarded on `skills/changed` and with the session, or read afresh for a session with no
//! live process and never held, the tool servers' prompts beside it, and the listeners that follow
//! a session's list as it changes, a session with no live process followed through reads at rest
//! that leave no Codex process behind.

use std::collections::HashMap;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use serde_json::{Map, Value};
use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_contracts::provider::driver::commands::{
    ProviderCommandBinding, ProviderCommandBindingGroup, ProviderCommandEntry,
    ProviderCommandListResponse,
};
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::list::BoundedVec;
use sidekicks_contracts::wire::text::{FreeFormText, NonEmptyText};
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::contract::params_and_results::ProviderCommandsSubscription;
use sidekicks_provider::driver::diagnostics::{
    DriverDiagnosticKind, DriverDiagnosticRecord, OnceReportedDiagnostics,
};
use sidekicks_provider::driver::ports::resolve_run_folder;
use sidekicks_provider::driver::run_control::PickedSkill;
use sidekicks_provider::driver::session_control::ProviderCommandsListener;
use sidekicks_provider::driver::session_pack::SkillPack;
use sidekicks_provider::driver::{
    ProviderAccountReader, SessionSpawnContextResolver, read_current_account,
};
use sidekicks_provider::port::server_prompts::ServerPromptPort;
use sidekicks_std::mutex_lock::lock;
use sidekicks_std::port_registration::PortRegistration;
use tokio::task::AbortHandle;

use crate::DESCRIPTOR;
use crate::app_server_protocol::{SKILLS_LIST_METHOD, SkillsListParams};
use crate::service::registry::CodexServiceRegistry;
use crate::service::supervisor::CodexService;
use crate::session::errors::CodexError;
use crate::transport::diagnostics::CodexTransportDiagnostic;

/// What one session's list is read from: its service, the account it runs on, its folder and the
/// run whose list it is.
#[derive(Clone)]
pub(crate) struct CodexCommandSource {
    /// The session.
    pub(crate) session_id: SessionId,
    /// The service its conversation is loaded on.
    pub(crate) service: Arc<CodexService>,
    /// The account.
    pub(crate) provider_account_id: ProviderAccountId,
    /// The session's own folder, or for a session with no live process the folder its runs work
    /// in: one service holds every session of the account, so the default folder would be the
    /// service's. `None` for a session that names no folder yet, which Codex reads in its own
    /// default folder.
    pub(crate) working_directory: Option<String>,
    /// The session's one live run, where one runs.
    pub(crate) run_id: Option<RunId>,
    /// The live conversation’s model and access setting.
    pub(crate) daybreak: Option<(String, bool)>,
}

impl CodexCommandSource {
    /// The source of a session with no live process: `service` on `provider_account_id`'s
    /// account, over `run_folder`, the folder the session's runs work in, `None` where it names
    /// none yet, with no run.
    pub(crate) fn at_rest(
        session_id: SessionId,
        service: Arc<CodexService>,
        provider_account_id: ProviderAccountId,
        run_folder: Option<&Path>,
    ) -> Self {
        Self {
            session_id,
            service,
            provider_account_id,
            working_directory: run_folder.map(|folder| folder.to_string_lossy().into_owned()),
            run_id: None,
            daybreak: None,
        }
    }
}

/// Finds a live session's source, `None` once it closed.
pub(crate) type CodexCommandSourceLookup =
    Arc<dyn Fn(SessionId) -> Option<CodexCommandSource> + Send + Sync>;

/// One `skills/list` reply's entries and the file each listed skill loads from.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct CodexSkillListing {
    /// The entries, in the reply's order.
    pub(crate) entries: Vec<ProviderCommandEntry>,
    /// Each skill with a file, by its name.
    pub(crate) skill_files: Vec<(PickedSkill, Option<String>)>,
}

/// Holds each session's listing and composes the reply from it, for every session of one driver,
/// and the listeners that follow each session's list and, for a session with no live record, a
/// read at rest on a service the registry holds or starts for that read alone.
pub(crate) struct CodexProviderCommandCache {
    server_prompts: Arc<PortRegistration<Arc<dyn ServerPromptPort>>>,
    source_for: CodexCommandSourceLookup,
    registry: Arc<CodexServiceRegistry>,
    spawn_contexts: Arc<PortRegistration<Arc<dyn SessionSpawnContextResolver>>>,
    provider_accounts: Arc<PortRegistration<Arc<dyn ProviderAccountReader>>>,
    /// The generation a held listing must be read under, counted for the whole cache and never
    /// reset, so a reused session id never matches an earlier read's.
    next_generation: AtomicU64,
    /// The ticket each send of a list takes as it starts, counted for the whole cache, so a
    /// listener is handed a list only when it is newer than the last one it was handed.
    next_ticket: AtomicU64,
    state: Mutex<CacheState>,
    /// The entry faults already logged, each logged once per kind.
    rejections: Mutex<OnceReportedDiagnostics>,
}

#[derive(Default)]
struct CacheState {
    listings: HashMap<SessionId, CodexSkillListing>,
    /// Each session's current generation; a read stores its listing only while it stands.
    generation_by_session: HashMap<SessionId, u64>,
    /// Each session's listeners, by their own id, each with the call that stops its watch of the
    /// tool servers' prompts.
    listeners: HashMap<SessionId, Vec<CommandListener>>,
    next_listener_id: u64,
    /// Each read at rest in flight, gone once it settles.
    reads_at_rest: HashMap<RestingReadKey, RestingRead>,
    /// Each session whose last list read failed, with that failure's words, reported once until a
    /// read of it succeeds or fails otherwise, so a session whose folder is not set up yet logs one
    /// failure, not one per opening.
    failing_sessions: HashMap<SessionId, String>,
}

// The session and the account its listeners named, `None` for the provider's current one, that one
// read at rest runs for.
type RestingReadKey = (SessionId, Option<ProviderAccountId>);

// One read at rest in flight: each listener waiting on it, whether a change came after the read
// began, so it reads once more before it answers, and its task, dropped with its last waiter.
struct RestingRead {
    waiters: Vec<RestingWaiter>,
    is_stale: bool,
    task: AbortHandle,
}

// A listener waiting on a read at rest, with the ticket of its latest send, which its answer is
// handed under.
struct RestingWaiter {
    listener_id: u64,
    ticket: u64,
}

// What a send of a list follows: a listener's subscribe, or a change, after which a read at rest
// begun before it is stale.
#[derive(Clone, Copy, PartialEq, Eq)]
enum ListSendReason {
    Subscribe,
    Change,
}

struct CommandListener {
    id: u64,
    listener: ProviderCommandsListener,
    /// The account it was subscribed with, which a read at rest reads on; `None` for the
    /// provider's current one.
    provider_account_id: Option<ProviderAccountId>,
    /// The ticket of the last list it was handed, `0` before the first.
    delivered_ticket: u64,
    stop_watching: Option<Box<dyn FnOnce() + Send>>,
}

/// A field of one listed skill the contract's bounds refused, or a skill that is no object.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CodexSkillRejection {
    /// A skill that is no object, which names nothing; dropped.
    NotAnObject,
    /// A name the bounds refuse; the skill is dropped.
    Name {
        /// The name's length, `None` where it was no text.
        name_length: Option<usize>,
    },
    /// A description the bounds refuse; the skill is kept without one.
    Description {
        /// The name's length.
        name_length: Option<usize>,
        /// The refused value's length, `None` where it was no text.
        value_length: Option<usize>,
    },
    /// A scope the bounds refuse; the skill is kept without one.
    Scope {
        /// The name's length.
        name_length: Option<usize>,
        /// The refused value's length, `None` where it was no text.
        value_length: Option<usize>,
    },
}

/// One `skills/list` reply's listing and every field reading it refused.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct CodexSkillListReading {
    /// The listing.
    pub(crate) listing: CodexSkillListing,
    /// The refusals, in the reply's order.
    pub(crate) rejections: Vec<CodexSkillRejection>,
}

// One optional field: read, undeclared, or refused by its bound with the refused value's length.
enum FieldReading<const MAX: usize> {
    Read(FreeFormText<MAX>),
    Undeclared,
    Rejected(Option<usize>),
}

impl CodexProviderCommandCache {
    /// A cache reading the tool servers' prompts through `server_prompts`, each live session's
    /// source through `source_for`, and a session with no live record at rest on `registry`'s
    /// services, in the folder `spawn_contexts` resolves, on the account `provider_accounts` makes
    /// current where the listener names none.
    pub(crate) fn new(
        server_prompts: Arc<PortRegistration<Arc<dyn ServerPromptPort>>>,
        source_for: CodexCommandSourceLookup,
        registry: Arc<CodexServiceRegistry>,
        spawn_contexts: Arc<PortRegistration<Arc<dyn SessionSpawnContextResolver>>>,
        provider_accounts: Arc<PortRegistration<Arc<dyn ProviderAccountReader>>>,
    ) -> Arc<Self> {
        Arc::new(Self {
            server_prompts,
            source_for,
            registry,
            spawn_contexts,
            provider_accounts,
            next_generation: AtomicU64::new(1),
            next_ticket: AtomicU64::new(1),
            state: Mutex::new(CacheState::default()),
            rejections: Mutex::new(OnceReportedDiagnostics::default()),
        })
    }

    /// The whole command list of one session: a live session's held listing, read once, or for a
    /// session with no live process a fresh read held nowhere.
    pub(crate) async fn compose_provider_command_list(
        &self,
        source: &CodexCommandSource,
    ) -> Result<ProviderCommandListResponse, CodexError> {
        let binding = ProviderCommandBinding {
            provider_name: DESCRIPTOR.provider_id(),
            provider_account_id: source.provider_account_id.clone(),
        };
        let mut entries = self.listing_for(source).await?.entries;
        entries.extend(crate::daybreak::command(source, &binding).await?);
        if let Some(port) = self.server_prompts.port() {
            entries.extend(port.read_prompts(source.session_id, binding.clone()).await);
        }
        let group = ProviderCommandBindingGroup {
            run_id: source.run_id,
            binding,
            entries,
        };
        Ok(ProviderCommandListResponse {
            bindings: BoundedVec::new(vec![group]).expect("one group is within the bounds"),
        })
    }

    /// Reads the provider after installing `pack`. A pick can arrive before a live list refresh.
    pub(crate) async fn read_listing(
        &self,
        source: &CodexCommandSource,
        pack: &SkillPack,
        force_reload: bool,
    ) -> Result<CodexSkillListing, CodexError> {
        let reply = request_skills(
            &source.service,
            source.working_directory.clone(),
            force_reload,
        )
        .await?;
        self.read_reply(
            source.session_id,
            &reply,
            source.provider_account_id.clone(),
            pack,
        )
    }

    /// Follows a session's list, idle or busy: `listener` gets the current list once it is read
    /// and each new one after Codex's skills or a tool server's prompts change, until the
    /// subscription drops. A session with no live record is read at rest, on
    /// `provider_account_id`'s account or the provider's current one with none, each time.
    pub(crate) fn subscribe(
        self: &Arc<Self>,
        session_id: SessionId,
        provider_account_id: Option<ProviderAccountId>,
        listener: ProviderCommandsListener,
    ) -> ProviderCommandsSubscription {
        let id = {
            let mut state = lock(&self.state);
            state.next_listener_id += 1;
            state.next_listener_id
        };
        let stop_watching = self.server_prompts.port().map(|port| {
            let cache = Arc::downgrade(self);
            let watched_account = provider_account_id.clone();
            port.watch_prompts(
                session_id,
                Arc::new(move || {
                    if let Some(cache) = cache.upgrade() {
                        cache.send_list(
                            session_id,
                            id,
                            watched_account.clone(),
                            ListSendReason::Change,
                        );
                    }
                }),
            )
        });
        lock(&self.state)
            .listeners
            .entry(session_id)
            .or_default()
            .push(CommandListener {
                id,
                listener,
                provider_account_id: provider_account_id.clone(),
                delivered_ticket: 0,
                stop_watching,
            });
        self.send_list(
            session_id,
            id,
            provider_account_id,
            ListSendReason::Subscribe,
        );
        let cache = Arc::downgrade(self);
        ProviderCommandsSubscription::new(move || {
            let Some(cache) = cache.upgrade() else {
                return;
            };
            let removed = {
                let mut state = lock(&cache.state);
                let listeners = state.listeners.entry(session_id).or_default();
                let removed = listeners
                    .iter()
                    .position(|kept| kept.id == id)
                    .map(|at| listeners.remove(at));
                if listeners.is_empty() {
                    state.listeners.remove(&session_id);
                }
                // A read at rest no listener waits on any more is dropped, its service with it.
                state.reads_at_rest.retain(|key, read| {
                    if key.0 == session_id {
                        read.waiters.retain(|waiter| waiter.listener_id != id);
                    }
                    let is_waited_on = !read.waiters.is_empty();
                    if !is_waited_on {
                        read.task.abort();
                    }
                    is_waited_on
                });
                removed
            };
            if let Some(stop_watching) = removed.and_then(|removed| removed.stop_watching) {
                stop_watching();
            }
        })
    }

    /// Discards a session's held listing after Codex's skills changed, then reads it again for
    /// its listeners.
    pub(crate) fn refresh(self: &Arc<Self>, session_id: SessionId) {
        self.discard_listing(session_id);
        let listeners: Vec<(u64, Option<ProviderAccountId>)> = lock(&self.state)
            .listeners
            .get(&session_id)
            .map_or_default(|listeners| {
                listeners
                    .iter()
                    .map(|kept| (kept.id, kept.provider_account_id.clone()))
                    .collect()
            });
        for (listener_id, provider_account_id) in listeners {
            self.send_list(
                session_id,
                listener_id,
                provider_account_id,
                ListSendReason::Change,
            );
        }
    }

    /// Forgets a closed session: its listing, its generation, its listeners and their watches, and
    /// its reads at rest, stopped with their services.
    pub(crate) fn forget_session(&self, session_id: SessionId) {
        let listeners = {
            let mut state = lock(&self.state);
            state.listings.remove(&session_id);
            state.generation_by_session.remove(&session_id);
            state.failing_sessions.remove(&session_id);
            state.reads_at_rest.retain(|key, read| {
                let is_session_read = key.0 == session_id;
                if is_session_read {
                    read.task.abort();
                }
                !is_session_read
            });
            state.listeners.remove(&session_id).unwrap_or_default()
        };
        for stop_watching in listeners.into_iter().filter_map(|kept| kept.stop_watching) {
            stop_watching();
        }
    }

    /// Clears a session's listing and generation together; a read in flight then stores nothing.
    pub(crate) fn discard_listing(&self, session_id: SessionId) {
        let mut state = lock(&self.state);
        state.listings.remove(&session_id);
        state.generation_by_session.remove(&session_id);
    }

    // A live session's held listing; for a session with no live process a read from `source`'s
    // service over its folder, stored nowhere, so a session that never comes back holds nothing.
    async fn listing_for(
        &self,
        source: &CodexCommandSource,
    ) -> Result<CodexSkillListing, CodexError> {
        if let Some(live) = (self.source_for)(source.session_id) {
            return self.held_listing_for(&live).await;
        }
        let pack = source.service.load_skill_pack(source.session_id).await?;
        self.read_listing(source, &pack, false).await
    }

    // The held listing, read from the provider if absent. The generation taken before the request
    // is checked again before storing, so a discard mid-flight leaves the reading unheld.
    async fn held_listing_for(
        &self,
        source: &CodexCommandSource,
    ) -> Result<CodexSkillListing, CodexError> {
        let generation = {
            let mut state = lock(&self.state);
            if let Some(held) = state.listings.get(&source.session_id) {
                return Ok(held.clone());
            }
            *state
                .generation_by_session
                .entry(source.session_id)
                .or_insert_with(|| self.next_generation.fetch_add(1, Ordering::Relaxed))
        };
        let pack = source.service.load_skill_pack(source.session_id).await?;
        let listing = self.read_listing(source, &pack, false).await?;
        let mut state = lock(&self.state);
        if state.generation_by_session.get(&source.session_id) == Some(&generation) {
            state.listings.insert(source.session_id, listing.clone());
        }
        Ok(listing)
    }

    fn read_reply(
        &self,
        session_id: SessionId,
        reply: &Value,
        provider_account_id: ProviderAccountId,
        pack: &SkillPack,
    ) -> Result<CodexSkillListing, CodexError> {
        let reading = read_codex_skill_listing(reply, provider_account_id, pack)?;
        let mut reported = lock(&self.rejections);
        for rejection in reading.rejections {
            reported.report(&rejection.record(session_id));
        }
        Ok(reading.listing)
    }

    // Reads the session's list and hands it to the listener `listener_id`: a live session's from
    // its own source, else through the one read at rest in flight for the session on the account
    // the listener named, begun if none is, which a change marks stale. The ticket taken as the
    // send starts lets only a list newer than the listener's last one through; a failed read is
    // reported once until the session's list reads again, and the listener waits for the next
    // list.
    fn send_list(
        self: &Arc<Self>,
        session_id: SessionId,
        listener_id: u64,
        provider_account_id: Option<ProviderAccountId>,
        reason: ListSendReason,
    ) {
        let ticket = self.next_ticket.fetch_add(1, Ordering::Relaxed);
        if let Some(source) = (self.source_for)(session_id) {
            let cache = Arc::clone(self);
            tokio::spawn(async move {
                let read = cache.compose_provider_command_list(&source).await;
                if let Some(list) = cache.settle_list_read(session_id, read.map_err(Into::into)) {
                    cache.deliver(session_id, listener_id, ticket, list);
                }
            });
            return;
        }
        let key = (session_id, provider_account_id);
        {
            let mut state = lock(&self.state);
            // A listener gone since the send was asked for, its session's close among the ways,
            // starts no read.
            let is_listening = state
                .listeners
                .get(&session_id)
                .is_some_and(|listeners| listeners.iter().any(|kept| kept.id == listener_id));
            if !is_listening {
                return;
            }
            if let Some(read) = state.reads_at_rest.get_mut(&key) {
                // A listener already waiting takes the newer ticket, so its answer goes out once.
                let waiting = read
                    .waiters
                    .iter_mut()
                    .find(|held| held.listener_id == listener_id);
                match waiting {
                    Some(held) => held.ticket = ticket,
                    None => read.waiters.push(RestingWaiter {
                        listener_id,
                        ticket,
                    }),
                }
                read.is_stale |= reason == ListSendReason::Change;
                return;
            }
            // Spawned under the lock, so the handle kept is this read's: the task waits on the
            // lock before it can settle.
            let cache = Arc::clone(self);
            let task_key = key.clone();
            let task = tokio::spawn(async move { cache.run_read_at_rest(task_key).await });
            let read = RestingRead {
                waiters: vec![RestingWaiter {
                    listener_id,
                    ticket,
                }],
                is_stale: false,
                task: task.abort_handle(),
            };
            state.reads_at_rest.insert(key, read);
        }
    }

    // Runs the read at rest `key` names to its end while any listener waits on it, once more where
    // a change came after it began, then forgets it and hands its answer to every listener that
    // waited on it, each under its own ticket, or reports its failure once. A change after that
    // second read began starts a read of its own once the answer is out, so changes that keep
    // coming hold no answer back and never run two reads at once.
    async fn run_read_at_rest(self: &Arc<Self>, key: RestingReadKey) {
        let (session_id, provider_account_id) = key.clone();
        let mut has_read_again = false;
        loop {
            let read = self
                .read_list_at_rest(session_id, provider_account_id.clone())
                .await;
            let settled = {
                let mut state = lock(&self.state);
                if let Some(held) = state.reads_at_rest.get_mut(&key)
                    && held.is_stale
                    && !has_read_again
                {
                    held.is_stale = false;
                    has_read_again = true;
                    continue;
                }
                state.reads_at_rest.remove(&key)
            };
            let (waiters, is_stale) = settled.map_or_default(|held| (held.waiters, held.is_stale));
            if let Some(list) = self.settle_list_read(session_id, read) {
                for waiter in &waiters {
                    self.deliver(session_id, waiter.listener_id, waiter.ticket, list.clone());
                }
            }
            if is_stale {
                for waiter in waiters {
                    self.send_list(
                        session_id,
                        waiter.listener_id,
                        provider_account_id.clone(),
                        ListSendReason::Subscribe,
                    );
                }
            }
            return;
        }
    }

    // The session's whole list read at rest in the folder its runs work in, Codex's own default
    // where the session names none yet, with no run, on `provider_account_id`'s home: through the
    // account's lasting service while it serves, else a service started for the read alone and
    // stopped once it settles. With no account the provider's current one is read on, on the
    // switching service where it is up now, which the read never starts, stops or waits for, else
    // on that account's home. Fails as the folder or the current account cannot be read, as a
    // service's start fails and as the read fails, a service that goes down mid-read among them.
    async fn read_list_at_rest(
        &self,
        session_id: SessionId,
        provider_account_id: Option<ProviderAccountId>,
    ) -> Result<ProviderCommandListResponse, DriverError> {
        let run_folder = resolve_run_folder(&self.spawn_contexts, session_id).await?;
        let follows_current = provider_account_id.is_none();
        let provider_account_id = match provider_account_id {
            Some(bound) => bound,
            None => read_current_account(&self.provider_accounts, DESCRIPTOR.provider_id()).await?,
        };
        let account = &provider_account_id;
        let guest = self.registry.session_guest(session_id, account).await?;
        let folder = run_folder.as_deref();
        // The `skills/list` and the compose, everything the read sends to the service.
        let read = |service: Arc<CodexService>| async move {
            let source = CodexCommandSource::at_rest(session_id, service, account.clone(), folder);
            Ok::<_, DriverError>(self.compose_provider_command_list(&source).await?)
        };
        if follows_current
            && let Some(service) = self.registry.serving_switching_service(guest.as_deref())
            && !service.is_coming_back()
        {
            return Box::pin(read(service)).await;
        }
        Box::pin(
            self.registry
                .read_on_account_home(account, guest.as_ref(), |service| Box::pin(read(service))),
        )
        .await
    }

    // The list `read` answered for `session_id`; a failure is reported where the session's last
    // read did not fail too, and answers none, its listeners waiting for the next list.
    fn settle_list_read(
        &self,
        session_id: SessionId,
        read: Result<ProviderCommandListResponse, DriverError>,
    ) -> Option<ProviderCommandListResponse> {
        let error = match read {
            Ok(list) => {
                lock(&self.state).failing_sessions.remove(&session_id);
                return Some(list);
            }
            Err(error) => error,
        };
        let words = error.to_string();
        let is_new = {
            let mut state = lock(&self.state);
            // A session no one listens to any more, a closed one among them, keeps no entry.
            !state.listeners.contains_key(&session_id)
                || state
                    .failing_sessions
                    .insert(session_id, words.clone())
                    .is_none_or(|reported| reported != words)
        };
        if is_new {
            CodexTransportDiagnostic::ProviderCommandListFailed {
                session_id,
                error: Box::new(error),
            }
            .report();
        }
        None
    }

    // Hands `list` to the listener `listener_id` while it still listens and `ticket` is newer than
    // the last list it was handed, under the state lock, so an older list never lands after it.
    fn deliver(
        &self,
        session_id: SessionId,
        listener_id: u64,
        ticket: u64,
        list: ProviderCommandListResponse,
    ) {
        let mut state = lock(&self.state);
        if let Some(kept) = state
            .listeners
            .get_mut(&session_id)
            .and_then(|listeners| listeners.iter_mut().find(|held| held.id == listener_id))
            && ticket > kept.delivered_ticket
        {
            kept.delivered_ticket = ticket;
            (kept.listener)(list);
        }
    }
}

/// Reads a `skills/list` reply, its per-folder groups joined, into its entries and each skill's
/// file. Fails for a reply with no `data` list: reading it as no skills would claim the provider
/// has none.
pub(crate) fn read_codex_skill_listing(
    reply: &Value,
    provider_account_id: ProviderAccountId,
    pack: &SkillPack,
) -> Result<CodexSkillListReading, CodexError> {
    let Some(groups) = reply.get("data").and_then(Value::as_array) else {
        return Err(CodexError::Transport {
            detail: format!(
                "The Codex app-server's \"{SKILLS_LIST_METHOD}\" reply carries no skill list."
            ),
            cause: None,
        });
    };
    let binding = ProviderCommandBinding {
        provider_name: DESCRIPTOR.provider_id(),
        provider_account_id,
    };
    let mut reading = CodexSkillListReading {
        listing: CodexSkillListing::default(),
        rejections: Vec::new(),
    };
    let skills = groups
        .iter()
        .filter_map(|group| group.get("skills")?.as_array())
        .flatten();
    for skill in skills {
        let Some(skill) = skill.as_object() else {
            reading.rejections.push(CodexSkillRejection::NotAnObject);
            continue;
        };
        if !crate::session_pack::visible(skill, pack) {
            continue;
        }
        let Some(entry) = read_skill_entry(skill, &binding, &mut reading.rejections) else {
            continue;
        };
        // A row with no readable file cannot be picked: no path but Codex's own reaches it.
        let path = skill
            .get("path")
            .and_then(Value::as_str)
            .and_then(|path| NonEmptyText::new(path.to_owned()));
        if let (Some(path), ProviderCommandEntry::Skill { name, .. }) = (path, &entry)
            && skill.get("enabled").and_then(Value::as_bool) != Some(false)
        {
            reading.listing.skill_files.push((
                PickedSkill {
                    name: NonEmptyText::new(name.as_str().to_owned())
                        .expect("a checked name is text"),
                    path,
                },
                skill
                    .get("pluginId")
                    .and_then(Value::as_str)
                    .map(str::to_owned),
            ));
        }
        reading.listing.entries.push(entry);
    }
    Ok(reading)
}

impl CodexSkillRejection {
    // The refused field's name, which the record and its once-per-kind key carry.
    fn field(self) -> &'static str {
        match self {
            Self::NotAnObject => "entry",
            Self::Name { .. } => "name",
            Self::Description { .. } => "description",
            Self::Scope { .. } => "scope",
        }
    }

    // The diagnostic record: lengths only, never the refused value.
    fn record(self, session_id: SessionId) -> DriverDiagnosticRecord {
        let (is_dropped, name_length, value_length) = match self {
            Self::NotAnObject => (true, None, None),
            Self::Name { name_length } => (true, name_length, None),
            Self::Description {
                name_length,
                value_length,
            }
            | Self::Scope {
                name_length,
                value_length,
            } => (false, name_length, value_length),
        };
        let disposition_reason = if is_dropped {
            "the provider published a skill entry the contract's own bounds refuse; it is dropped \
             from this reply and its siblings are unaffected"
        } else {
            "the provider declared a skill field the contract's own bounds refuse; the entry is \
             kept and the field reads absent, which on this contract means the provider declared \
             none"
        };
        DriverDiagnosticRecord {
            provider: DESCRIPTOR.provider_id(),
            provider_account_id: None,
            kind: DriverDiagnosticKind::ProviderCommandEntryRejected,
            raw_wire_type: Some(format!("{SKILLS_LIST_METHOD}:{}", self.field())),
            disposition_reason: disposition_reason.to_owned(),
            details: Map::from_iter([
                ("sessionId".to_owned(), Value::from(session_id.to_string())),
                ("entryKind".to_owned(), Value::from("skill")),
                ("rejectedField".to_owned(), Value::from(self.field())),
                ("dropped".to_owned(), Value::from(is_dropped)),
                (
                    "nameLength".to_owned(),
                    name_length.map_or(Value::Null, Value::from),
                ),
                (
                    "rejectedValueLength".to_owned(),
                    value_length.map_or(Value::Null, Value::from),
                ),
            ]),
        }
    }
}

/// Reads the working folder's skills, forcing a rescan after a pack change.
pub(crate) async fn request_skills(
    service: &CodexService,
    working_directory: Option<String>,
    force_reload: bool,
) -> Result<Value, CodexError> {
    let params = SkillsListParams {
        cwds: working_directory.into_iter().collect(),
        force_reload: force_reload.then_some(true),
    };
    let reply = service
        .connection()?
        .request(SKILLS_LIST_METHOD, &params)
        .await?;
    serde_json::from_str(reply.get()).map_err(|error| CodexError::Transport {
        detail: format!("The Codex service's \"{SKILLS_LIST_METHOD}\" reply is no JSON."),
        cause: Some(Box::new(error)),
    })
}

// One listed skill as its entry, each field the bounds refuse recorded; only a refused name drops
// it. `enabled` is the provider's own value, absent where it published none.
fn read_skill_entry(
    skill: &Map<String, Value>,
    binding: &ProviderCommandBinding,
    rejections: &mut Vec<CodexSkillRejection>,
) -> Option<ProviderCommandEntry> {
    let raw_name = skill.get("name").and_then(Value::as_str);
    let name_length = raw_name.map(|name| name.chars().count());
    let Some(name) = raw_name.and_then(|name| FreeFormText::new(name.to_owned()).ok()) else {
        rejections.push(CodexSkillRejection::Name { name_length });
        return None;
    };
    let description = match read_field(skill.get("description"), true) {
        FieldReading::Read(text) => Some(text),
        FieldReading::Undeclared => None,
        FieldReading::Rejected(value_length) => {
            rejections.push(CodexSkillRejection::Description {
                name_length,
                value_length,
            });
            None
        }
    };
    let scope = match read_field(skill.get("scope"), false) {
        FieldReading::Read(text) => Some(text),
        FieldReading::Undeclared => None,
        FieldReading::Rejected(value_length) => {
            rejections.push(CodexSkillRejection::Scope {
                name_length,
                value_length,
            });
            None
        }
    };
    Some(ProviderCommandEntry::Skill {
        name,
        description,
        argument_hint: None,
        scope,
        enabled: skill.get("enabled").and_then(Value::as_bool),
        binding: binding.clone(),
        server: None,
        title: None,
    })
}

// Reads an optional field against its bound; `is_blank_undeclared` is per field, since only some
// members can say "none" with blank text.
fn read_field<const MAX: usize>(
    raw: Option<&Value>,
    is_blank_undeclared: bool,
) -> FieldReading<MAX> {
    match raw {
        None | Some(Value::Null) => FieldReading::Undeclared,
        Some(Value::String(text)) if is_blank_undeclared && text.trim().is_empty() => {
            FieldReading::Undeclared
        }
        Some(Value::String(text)) => match FreeFormText::new(text.clone()) {
            Ok(text) => FieldReading::Read(text),
            Err(_) => FieldReading::Rejected(Some(text.chars().count())),
        },
        Some(_) => FieldReading::Rejected(None),
    }
}
