//! The Codex driver's provider commands: the reader that turns a `skills/list` reply into command
//! entries and the file each skill loads from, the per-session listing, read once per live session
//! and discarded on `skills/changed` and with the session, or read afresh for a session with no
//! live process and never held, the tool servers' prompts beside it, and the listeners that follow
//! a session's list as it changes, a session with no live process followed through reads at rest
//! that leave no Codex process behind.

use std::collections::HashMap;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, Weak};

use serde_json::{Map, Value};
use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_contracts::provider::driver::commands::{
    ProviderCommandBinding, ProviderCommandBindingGroup, ProviderCommandEntry,
    ProviderCommandListResponse,
};
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::run::queue::QueuedSkillPick;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::list::BoundedVec;
use sidekicks_contracts::wire::text::{FreeFormText, NonEmptyText};
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::diagnostics::{
    DriverDiagnosticKind, DriverDiagnosticRecord, OnceReportedDiagnostics,
};
use sidekicks_provider::driver::mcp_server::status::McpServerStatusSink;
use sidekicks_provider::driver::run_control::PickedSkill;
use sidekicks_provider::driver::session_control::ProviderCommandsListener;
use sidekicks_provider::driver::session_pack::SkillPack;
use sidekicks_provider::driver::{ProviderAccountReader, SessionSpawnContextResolver};
use sidekicks_provider::port::run_host::RunHost;
use sidekicks_provider::port::server_prompts::{PromptRegistration, ServerPromptPort};
use sidekicks_std::mutex_lock::lock;
use sidekicks_std::port_registration::PortRegistration;
use tokio::task::AbortHandle;

use crate::DESCRIPTOR;
use crate::app_server_protocol::{SKILLS_LIST_METHOD, SkillsListParams};
use crate::mcp::proxy::CodexProxy;
use crate::service::registry::CodexServiceRegistry;
use crate::service::supervisor::CodexService;
use crate::session::errors::CodexError;
use crate::transport::connection::CodexAppServerConnection;

mod subscriptions;

/// What one session's list is read from: its service, the account it runs on, its folder and the
/// run whose list it is.
#[derive(Clone)]
pub(crate) struct CodexCommandSource {
    /// The session.
    pub(crate) session_id: SessionId,
    /// The service its conversation is loaded on.
    pub(crate) service: Arc<CodexService>,
    /// The conversation that owns the tool-server registrations.
    pub(crate) proxy: Option<Weak<CodexProxy>>,
    /// The account.
    pub(crate) provider_account_id: ProviderAccountId,
    /// The session's own folder, or for a session with no live process the folder its runs work
    /// in: one service holds every session of the account, so the default folder would be the
    /// service's. `None` for a session that names no folder yet, which Codex reads in its own
    /// default folder.
    pub(crate) working_directory: Option<String>,
    /// The session's one live run, where one runs.
    pub(crate) run_id: Option<RunId>,
    /// The exact connection that supplied the live session's view.
    pub(crate) connection: Weak<CodexAppServerConnection>,
    /// A live session or the recorded thread on its own home.
    pub(crate) daybreak: Option<crate::daybreak::CommandThread>,
}

impl CodexCommandSource {
    fn binding(&self) -> ProviderCommandBinding {
        ProviderCommandBinding {
            provider_name: DESCRIPTOR.provider_id(),
            provider_account_id: self.provider_account_id.clone(),
        }
    }

    fn prompt_registration(&self) -> Option<PromptRegistration> {
        let proxy = self.proxy.as_ref()?.upgrade()?;
        if !proxy.is_live() || proxy.origin()?.0 != &self.provider_account_id {
            return None;
        }
        Some(PromptRegistration {
            id: proxy.binding_id()?,
            producer: proxy,
        })
    }

    fn list(&self, entries: Vec<ProviderCommandEntry>) -> ProviderCommandListResponse {
        let group = ProviderCommandBindingGroup {
            run_id: self.run_id,
            binding: self.binding(),
            entries,
        };
        ProviderCommandListResponse {
            bindings: BoundedVec::new(vec![group]).expect("one group is within the bounds"),
        }
    }

    /// Never follow a reconnect or payer switch with a request prepared from an old view.
    pub(crate) fn current_connection(&self) -> Option<Arc<CodexAppServerConnection>> {
        self.connection.upgrade().filter(|dial| {
            if self.service.kind().uses_app_settings() {
                self.service
                    .serves_account_on(&self.provider_account_id, dial)
            } else {
                self.service.is_current_connection(dial)
            }
        })
    }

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
            connection: service
                .connection()
                .map(|dial| Arc::downgrade(&dial))
                .unwrap_or_default(),
            service,
            provider_account_id,
            working_directory: run_folder.map(|folder| folder.to_string_lossy().into_owned()),
            run_id: None,
            proxy: None,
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

/// Resolve original choices against this exact listing and pack, including the plugin ID.
/// The provider is the only source of a path sent as input.
pub(crate) fn picked_skills(
    pack: &SkillPack,
    listed: &[(PickedSkill, Option<String>)],
    picks: &[QueuedSkillPick],
) -> Result<Vec<PickedSkill>, DriverError> {
    picks
        .iter()
        .map(|pick| {
            let grant = pack
                .grants
                .iter()
                .find(|grant| &grant.source == pick)
                .ok_or_else(|| DriverError::SkillNotListed(Box::new(pick.clone())))?;
            let expected_plugin = grant
                .plugin
                .as_ref()
                .map(|plugin| format!("{plugin}@{}", pack.name))
                .or_else(|| grant.installed_plugin_id.clone());
            let expected_name = grant
                .command
                .strip_prefix(crate::DESCRIPTOR.skill_call_sigil)
                .expect("the registered call form carries this provider's sigil");
            listed
                .iter()
                .find(|(skill, plugin)| {
                    skill.name.as_str() == expected_name
                        && *plugin == expected_plugin
                        && (plugin.is_some()
                            || Path::new(skill.path.as_str()).parent()
                                == Some(Path::new(pick.folder_path.as_str())))
                })
                .map(|(skill, _)| skill.clone())
                .ok_or_else(|| DriverError::SkillNotListed(Box::new(pick.clone())))
        })
        .collect()
}

/// Holds each session's listing and composes the reply from it, for every session of one driver,
/// and the listeners that follow each session's list and, for a session with no live record, a
/// read at rest on a service the registry holds or starts for that read alone.
pub(crate) struct CodexProviderCommandCache {
    run_engine: Arc<PortRegistration<Arc<dyn RunHost>>>,
    server_prompts: Arc<PortRegistration<Arc<dyn ServerPromptPort>>>,
    source_for: CodexCommandSourceLookup,
    registry: Arc<CodexServiceRegistry>,
    spawn_contexts: Arc<PortRegistration<Arc<dyn SessionSpawnContextResolver>>>,
    provider_accounts: Arc<PortRegistration<Arc<dyn ProviderAccountReader>>>,
    /// The generation a held listing must be read under, counted for the whole cache and never
    /// reset, so a reused session id never matches an earlier read's.
    next_generation: AtomicU64,
    /// A ticket expires as soon as the listener requests a replacement, even if the read fails.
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

// Each read resolves the latest handle on the relevant home.
#[derive(Clone, PartialEq, Eq, Hash)]
struct RestingReadKey {
    session_id: SessionId,
    account: Option<ProviderAccountId>,
}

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
    resting: RestingReadKey,
    requested_ticket: u64,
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
        run_engine: Arc<PortRegistration<Arc<dyn RunHost>>>,
        server_prompts: Arc<PortRegistration<Arc<dyn ServerPromptPort>>>,
        source_for: CodexCommandSourceLookup,
        registry: Arc<CodexServiceRegistry>,
        spawn_contexts: Arc<PortRegistration<Arc<dyn SessionSpawnContextResolver>>>,
        provider_accounts: Arc<PortRegistration<Arc<dyn ProviderAccountReader>>>,
    ) -> Arc<Self> {
        Arc::new(Self {
            run_engine,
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

    /// Add current prompts and provider commands to a live session's cached skills
    /// or an uncached read on its recorded home. Reject a displaced source.
    pub(crate) async fn command_entries(
        &self,
        source: &CodexCommandSource,
        live: bool,
    ) -> Result<Vec<ProviderCommandEntry>, CodexError> {
        let binding = source.binding();
        let registration = source.prompt_registration();
        let mut entries = if live {
            self.held_listing_for(source).await?
        } else {
            self.read_listing(source, false).await?.1
        }
        .entries;
        entries.extend(
            crate::daybreak::command(source, &binding)
                .await
                .inspect_err(crate::daybreak::report_access_error)
                .unwrap_or_default(),
        );
        if let (Some(port), Some(registration)) = (self.server_prompts.port(), registration) {
            entries.extend(
                port.read_prompts(source.session_id, binding, registration)
                    .await,
            );
        }
        self.check_source(source, live)?;
        Ok(entries)
    }

    fn check_source(&self, source: &CodexCommandSource, live: bool) -> Result<(), CodexError> {
        if source.current_connection().is_none()
            || (live
                && (self.source_for)(source.session_id).is_none_or(|now| {
                    !source.connection.ptr_eq(&now.connection)
                        || source.proxy.as_ref().map(Weak::as_ptr)
                            != now.proxy.as_ref().map(Weak::as_ptr)
                        || source.provider_account_id != now.provider_account_id
                        || source.working_directory != now.working_directory
                        || source.daybreak != now.daybreak
                }))
        {
            return Err(CodexError::Driver(crate::account::switch::changed_service()));
        }
        Ok(())
    }

    /// Resolve picks from the same fresh, authorized pack that produced their listing.
    pub(crate) async fn resolve_skills(
        &self,
        source: &CodexCommandSource,
        live: bool,
    ) -> Result<(Arc<SkillPack>, CodexSkillListing), CodexError> {
        let read = self.read_listing(source, true).await?;
        self.check_source(source, live)?;
        Ok(read)
    }

    async fn read_listing(
        &self,
        source: &CodexCommandSource,
        force_reload: bool,
    ) -> Result<(Arc<SkillPack>, CodexSkillListing), CodexError> {
        let connection = source
            .current_connection()
            .ok_or_else(|| CodexError::Driver(crate::account::switch::changed_service()))?;
        let (pack, reply) = request_skill_listing(
            &source.service,
            source.session_id,
            &source.provider_account_id,
            &connection,
            source.working_directory.clone(),
            force_reload,
        )
        .await?;
        let listing = self.read_reply(
            source.session_id,
            &reply,
            source.provider_account_id.clone(),
            &pack,
        )?;
        Ok((pack, listing))
    }

    /// Clears a session's listing and generation together; a read in flight then stores nothing.
    pub(crate) fn discard_listing(&self, session_id: SessionId) {
        let mut state = lock(&self.state);
        state.listings.remove(&session_id);
        state.generation_by_session.remove(&session_id);
        if let Some(listeners) = state.listeners.get_mut(&session_id) {
            for listener in listeners {
                listener.requested_ticket = 0;
            }
        }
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
        let (_, listing) = self.read_listing(source, false).await?;
        self.check_source(source, true)?;
        let mut state = lock(&self.state);
        if state.generation_by_session.get(&source.session_id) == Some(&generation) {
            state.listings.insert(source.session_id, listing.clone());
        }
        Ok(listing)
    }

    /// Filter a provider reply against the pack already authorized for the read.
    pub(crate) fn read_reply(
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
}

/// Read the provider's files and the matching grants on one connection. Input
/// dispatch also holds the payer until the provider has answered the write.
pub(crate) async fn request_skill_listing(
    service: &CodexService,
    session_id: SessionId,
    account: &ProviderAccountId,
    connection: &CodexAppServerConnection,
    folder: Option<String>,
    force_reload: bool,
) -> Result<(Arc<SkillPack>, Value), CodexError> {
    let pack = service
        .load_skill_pack(session_id, account, connection)
        .await?;
    let _payer = service
        .kind()
        .uses_app_settings()
        .then(|| service.hold_payer(account, connection))
        .transpose()?;
    let reply = request_skills(connection, folder, force_reload).await?;
    Ok((pack, reply))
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
    connection: &CodexAppServerConnection,
    working_directory: Option<String>,
    force_reload: bool,
) -> Result<Value, CodexError> {
    let params = SkillsListParams {
        cwds: working_directory.into_iter().collect(),
        force_reload: force_reload.then_some(true),
    };
    let reply = connection.request(SKILLS_LIST_METHOD, &params).await?;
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
