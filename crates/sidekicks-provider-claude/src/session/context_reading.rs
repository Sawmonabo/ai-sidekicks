//! A Claude Code session's context reading: `get_context_usage` read after the process's
//! `system/init`, after each turn-ending `result`, after each `system/compact_boundary`, after each
//! of Claude Code's model fallback frames and after each cut of the conversation that landed, never
//! on a timer. Each read is published for the ring and the `Context` section and, where it follows
//! a run's turn, filed on that run as its context-window row; a read after `system/init`, after a
//! cut, or after a compaction no run holds follows no run and is only published. Between reads,
//! each lead assistant message's usage gives a mid-turn reading on the last read's window, which
//! the next read replaces, and a turn too long for the window files a row marked exceeded with no
//! counts. A helper gets no row. Whether the session compacts, which the stream reads off Claude
//! Code's `status` frames, goes to the same intake. A memory file the account folder stands in for
//! is named as the person's own.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use serde::Deserialize;
use serde_json::value::RawValue;
use sidekicks_contracts::agent::definition::binding::ProviderToken;
use sidekicks_contracts::context_window::ContextWindowSource;
use sidekicks_contracts::event::usage::UsageContextWindowUpdatedPayload;
use sidekicks_contracts::free_form_string::FilesystemPath;
use sidekicks_contracts::provider::settings::CompactPercent;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::session::inspector::{
    SessionCompactionBound, SessionContextBreakdown, SessionContextCategory,
    SessionContextCategoryKind, SessionContextPart, SessionContextReading, SessionContextUsage,
};
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_contracts::wire::number::Percent;
use sidekicks_contracts::wire::text::{ComposedText, FreeFormText};
use sidekicks_provider::driver::context_window::{
    BOTTOM_STOP_HEADROOM_PERCENT, CompactionSetting, share_percent,
};
use sidekicks_provider::driver::diagnostics::DriverDiagnosticKind;
use sidekicks_provider::driver::error_causes::ModelCatalogUnreadable;
use sidekicks_provider::driver::session_control::ResolvedModel;
use sidekicks_provider::lenient_json::{Lenient, LenientList, read_lenient};
use sidekicks_provider::lenient_object;
use sidekicks_provider::port::context_reading_publisher::ContextReadingPublisher;
use sidekicks_provider::port::inbound_dispatch::InboundDispatch;
use sidekicks_provider::process_identity::ProviderProcessIdentity;
use sidekicks_provider::run::delivery::{DeliveryBinding, InboundDelivery, LateAppendableRow};
use sidekicks_provider::usage_delta_accountant::UsageAxisCounts;
use sidekicks_std::mutex_lock::lock;
use sidekicks_std::port_registration::PortRegistration;
use tokio::sync::oneshot;

use crate::DESCRIPTOR;
use crate::capabilities::{
    CLAUDE_LARGER_WINDOW_MARK, has_larger_window_mark, without_larger_window_mark,
};
use crate::compaction::bound::{ClaudeCompaction, ClaudeCompactionFigures};
use crate::delivery::stream::ClaudeSessionStreams;
use crate::run::routes::ClaudeBoundRun;
use crate::session::arrivals::deliver_in_session_order;
use crate::session::controls::claude_full_model_id;
use crate::session::errors::{ClaudeSessionError, record_unheard_claude_failure};
use crate::session::establishment::spawn_sources::ClaudeSpawnSources;
use crate::session::inspector_reads::ClaudeInspectorReads;
use crate::session::person_files::ClaudePersonFiles;
use crate::session::state::LiveClaudeSession;
use crate::session::transport::channel::ClaudeProcessChannel;
use crate::session::transport::control::{ClaudeContextUsageDetail, ClaudeControlRequest};
use crate::session::transport::declarations::{
    ClaudeInitializeDeclaration, ClaudeMessageUsageObservation,
};

/// The rows of Claude Code's report that make the session's fixed start: what every turn loads
/// before its first message.
const CLAUDE_FIXED_START_ROWS: [&str; 6] = [
    "system_prompt",
    "system_tools",
    "mcp_tools",
    "custom_agents",
    "memory_files",
    "skills",
];

// The members of a `get_context_usage` reply the reading reads.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ClaudeContextReply {
    #[serde(default, deserialize_with = "read_lenient")]
    categories: Option<LenientList<ClaudeContextRow>>,
    #[serde(default)]
    total_tokens: Option<Box<RawValue>>,
    #[serde(default)]
    max_tokens: Option<Box<RawValue>>,
    #[serde(default)]
    raw_max_tokens: Option<Box<RawValue>>,
    #[serde(default)]
    auto_compact_threshold: Option<Box<RawValue>>,
    #[serde(default, deserialize_with = "read_lenient")]
    autocompact_source: Option<String>,
    #[serde(default, deserialize_with = "read_lenient")]
    model: Option<String>,
    #[serde(default, deserialize_with = "read_lenient")]
    memory_files: Option<LenientList<ClaudeNamedPart>>,
    #[serde(default, deserialize_with = "read_lenient")]
    mcp_tools: Option<LenientList<ClaudeNamedPart>>,
    #[serde(default, deserialize_with = "read_lenient")]
    agents: Option<LenientList<ClaudeNamedPart>>,
    #[serde(default, deserialize_with = "read_lenient")]
    system_tools: Option<LenientList<ClaudeNamedPart>>,
    #[serde(default, deserialize_with = "read_lenient")]
    system_prompt_sections: Option<LenientList<ClaudeNamedPart>>,
    #[serde(default, deserialize_with = "read_lenient")]
    skills: Option<ClaudeSkillsRow>,
}

// One row of the report.
#[derive(Deserialize)]
struct ClaudeContextRow {
    #[serde(default, deserialize_with = "read_lenient")]
    id: Option<String>,
    #[serde(default, deserialize_with = "read_lenient")]
    name: Option<String>,
    #[serde(default)]
    tokens: Option<Box<RawValue>>,
    #[serde(default, deserialize_with = "read_lenient")]
    kind: Option<String>,
}

// One named part of a row: a memory file by its path, a tool by its name, an agent by its type.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ClaudeNamedPart {
    #[serde(default, deserialize_with = "read_lenient")]
    name: Option<String>,
    #[serde(default, deserialize_with = "read_lenient")]
    path: Option<String>,
    #[serde(default, deserialize_with = "read_lenient")]
    agent_type: Option<String>,
    #[serde(default)]
    tokens: Option<Box<RawValue>>,
}

// The skills row's parts.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ClaudeSkillsRow {
    #[serde(default, deserialize_with = "read_lenient")]
    skill_frontmatter: Option<LenientList<ClaudeNamedPart>>,
}

lenient_object!(
    ClaudeContextReply,
    ClaudeContextRow,
    ClaudeNamedPart,
    ClaudeSkillsRow
);

/// One read of a session's context, composed: the reading the ring and the section read, and the
/// window figures its row carries.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct ClaudeContextRead {
    /// The reading.
    pub(crate) reading: SessionContextReading,
    /// The model Claude Code read it on.
    pub(crate) model: Option<String>,
    /// The memory files the read named, each a filesystem path carries.
    pub(crate) memory_files: Vec<FilesystemPath>,
}

// What one session's reads hold, all of one process's: the process; the last read; the read task
// under way, by its number, with whether another read was asked behind it, the runs those asks
// follow and the openings waiting for it; and the last lead message whose usage gave a mid-turn
// reading, with its counts.
struct ClaudeSessionReads {
    process: ProviderProcessIdentity,
    last: Option<ClaudeContextRead>,
    reading_task: Option<u64>,
    is_asked_again: bool,
    waiting_runs: Vec<ClaudeBoundRun>,
    opening_waits: Vec<oneshot::Sender<()>>,
    mid_turn_message: Option<(String, UsageAxisCounts)>,
    is_waiting_for_reply: bool,
}

/// Every live session's context reads, the latest of each, and where they go.
pub(crate) struct ClaudeContextReadings {
    publisher: Arc<PortRegistration<Arc<dyn ContextReadingPublisher>>>,
    dispatch: Arc<dyn InboundDispatch>,
    streams: Arc<ClaudeSessionStreams>,
    inspector_reads: Arc<ClaudeInspectorReads>,
    sources: Arc<ClaudeSpawnSources>,
    sessions: Mutex<HashMap<SessionId, ClaudeSessionReads>>,
    next_reading_task: AtomicU64,
}

impl ClaudeContextReadings {
    /// Readings published through `publisher` once registered, their rows filed through
    /// `dispatch` in each session's order on `streams`, and the memory files each names kept in
    /// `inspector_reads`, the person's own named where `sources` place them.
    pub(crate) fn new(
        publisher: Arc<PortRegistration<Arc<dyn ContextReadingPublisher>>>,
        dispatch: Arc<dyn InboundDispatch>,
        streams: Arc<ClaudeSessionStreams>,
        inspector_reads: Arc<ClaudeInspectorReads>,
        sources: Arc<ClaudeSpawnSources>,
    ) -> Self {
        Self {
            publisher,
            dispatch,
            streams,
            inspector_reads,
            sources,
            sessions: Mutex::default(),
            next_reading_task: AtomicU64::new(0),
        }
    }

    /// Reads `live`'s context from its process and files it on `run` where the read follows that
    /// run's turn; returns at once. A read asked while one is under way runs once that one ends
    /// and is filed on every run asked for meanwhile, so a burst of asks costs two reads. A
    /// refused read is recorded.
    pub(crate) fn request_read(
        self: &Arc<Self>,
        live: &Arc<LiveClaudeSession>,
        run: Option<ClaudeBoundRun>,
    ) {
        let task = {
            let mut sessions = lock(&self.sessions);
            let reads = ClaudeSessionReads::of_process(&mut sessions, live);
            if reads.reading_task.is_some() {
                reads.is_asked_again = true;
                reads.wait_for_read(run);
                return;
            }
            let task = self.next_reading_task.fetch_add(1, Ordering::Relaxed);
            reads.reading_task = Some(task);
            task
        };
        self.start_reading(live, task, Vec::from_iter(run));
    }

    /// One read of `live`'s context for an opening of its inspector, filed on no run, joining the
    /// read under way where there is one; like every read it refreshes the reading and the kept
    /// memory files. Returns once that read is held or failed, or the session is forgotten.
    pub(crate) async fn read_for_opening(self: &Arc<Self>, live: &Arc<LiveClaudeSession>) {
        let (opening, read) = oneshot::channel();
        let task = {
            let mut sessions = lock(&self.sessions);
            let reads = ClaudeSessionReads::of_process(&mut sessions, live);
            reads.opening_waits.push(opening);
            if reads.reading_task.is_some() {
                None
            } else {
                let task = self.next_reading_task.fetch_add(1, Ordering::Relaxed);
                reads.reading_task = Some(task);
                Some(task)
            }
        };
        if let Some(task) = task {
            self.start_reading(live, task, Vec::new());
        }
        // A sender dropped with its forgotten session ends the wait too.
        let _read = read.await;
    }

    // Starts the read task numbered `task` on `live`, filing its first read on `runs`; it reads
    // again while reads are asked behind it, and wakes the waiting openings after each read.
    fn start_reading(
        self: &Arc<Self>,
        live: &Arc<LiveClaudeSession>,
        task: u64,
        mut runs: Vec<ClaudeBoundRun>,
    ) {
        let readings = Arc::clone(self);
        let live = Arc::clone(live);
        tokio::spawn(async move {
            loop {
                readings.read_once(&live, task, &runs).await;
                let mut sessions = lock(&readings.sessions);
                // A session forgotten, or held by a later process's task, is no longer this one's.
                let Some(reads) = sessions
                    .get_mut(&live.session_id)
                    .filter(|reads| reads.reading_task == Some(task))
                else {
                    return;
                };
                for opening in std::mem::take(&mut reads.opening_waits) {
                    // An opening that stopped waiting has nothing to wake.
                    let _woken = opening.send(());
                }
                if !reads.is_asked_again {
                    reads.reading_task = None;
                    return;
                }
                reads.is_asked_again = false;
                runs = std::mem::take(&mut reads.waiting_runs);
            }
        });
    }

    /// The mid-turn reading the lead's assistant message gives on the last read's window from its
    /// `usage`, published, with the row to file on `run_id`; `None` before any read, for a message
    /// that carries no input counts, and for a message whose counts did not change since its last
    /// frame, since Claude Code repeats a message's usage on each of its content frames.
    pub(crate) fn read_mid_turn(
        &self,
        session_id: SessionId,
        run_id: RunId,
        usage: &ClaudeMessageUsageObservation,
    ) -> Option<LateAppendableRow> {
        let counts = &usage.counts;
        let used = [counts.input, counts.cache_write_input, counts.cached_input]
            .into_iter()
            .flatten()
            .reduce(u64::saturating_add)?;
        let last = {
            let mut sessions = lock(&self.sessions);
            let reads = sessions.get_mut(&session_id)?;
            reads.is_waiting_for_reply = false;
            let last = reads.last.clone()?;
            let message = (usage.message_id.clone(), *counts);
            if reads.mid_turn_message.as_ref() == Some(&message) {
                return None;
            }
            reads.mid_turn_message = Some(message);
            last
        };
        let window = last.reading.window_tokens.get();
        let figure = |tokens: Option<u64>| SafeInt::<0>::new(tokens.unwrap_or(0));
        let reading = SessionContextReading {
            usage: Some(SessionContextUsage {
                used_tokens: SafeInt::new(used)?,
                used_percent: Percent::new(share_percent(used, window))?,
                breakdown: SessionContextBreakdown::Totals {
                    categories: None,
                    cached_input_tokens: figure(counts.cached_input)?,
                    input_tokens: figure(counts.input)?,
                    output_tokens: figure(counts.output)?,
                    reasoning_tokens: figure(counts.reasoning_output)?,
                },
            }),
            ..last.reading
        };
        if let Some(publisher) = self.publisher.port() {
            publisher.publish_context_reading(reading.clone(), None);
        }
        Some(window_row(
            &ClaudeContextRead {
                reading,
                model: last.model,
                memory_files: last.memory_files,
            },
            Some(run_id),
        ))
    }

    /// Publishes whether a compaction of the session's conversation runs now, once the publisher
    /// is registered.
    pub(crate) fn publish_compacting(&self, session_id: SessionId, is_compacting: bool) {
        if let Some(publisher) = self.publisher.port() {
            publisher.publish_compacting(session_id, is_compacting);
        }
    }

    /// Forgets the reads of `session_id`'s process `process`, which is gone; a later process's
    /// reads of the session are kept.
    pub(crate) fn forget_process(&self, session_id: SessionId, process: ProviderProcessIdentity) {
        let mut sessions = lock(&self.sessions);
        if sessions
            .get(&session_id)
            .is_some_and(|reads| reads.process == process)
        {
            sessions.remove(&session_id);
        }
    }

    // Publishes `read`, made by the read task numbered `task`, and keeps it as the session's
    // last, which later mid-turn readings are made on; answers whether it did. A read whose
    // session was forgotten while it was under way, or whose task a later process's took over,
    // is neither published nor held.
    fn hold_read(
        &self,
        session_id: SessionId,
        task: u64,
        read: ClaudeContextRead,
        follows_turn: bool,
    ) -> bool {
        let mut sessions = lock(&self.sessions);
        let Some(reads) = sessions
            .get_mut(&session_id)
            .filter(|reads| reads.reading_task == Some(task))
        else {
            return false;
        };
        reads.is_waiting_for_reply &= !follows_turn;
        if let Some(publisher) = self.publisher.port() {
            let mut reading = read.reading.clone();
            // The startup read measures the fixed start before a new conversation has a reply.
            if reads.is_waiting_for_reply {
                reading.usage = None;
            }
            publisher.publish_context_reading(reading, None);
        }
        reads.last = Some(read);
        true
    }

    async fn read_once(&self, live: &LiveClaudeSession, task: u64, runs: &[ClaudeBoundRun]) {
        let turn = live.compaction_changes.lock().await;
        let reply = match request_claude_context_usage(&*live.channel).await {
            Ok(reply) => reply,
            Err(error) => {
                record_unheard_claude_failure(
                    DriverDiagnosticKind::ProcessReportFailed,
                    live.session_id,
                    "the context read",
                    &error,
                );
                return;
            }
        };
        let config_folder = live
            .spawn_bound_legs
            .host_config_folder()
            .expect("every Claude Code home names its config folder");
        let person_settings_file = self
            .sources
            .person_settings_file(live.spawn_bound_legs.guest.as_deref())
            .await;
        let person_files = ClaudePersonFiles {
            config_folder: &config_folder,
            person_settings_file: &person_settings_file,
        };
        let Some(read) = compose_claude_context_read(
            live.session_id,
            reply.as_deref(),
            person_files,
            lock(&live.settings).compaction,
        ) else {
            return;
        };
        if !self.hold_read(live.session_id, task, read.clone(), !runs.is_empty()) {
            return;
        }
        if let Some(figures) = &mut lock(&live.settings).compaction.figures {
            figures.bottom_stop_percent = read
                .reading
                .compaction
                .as_ref()
                .and_then(|bound| bound.bottom_stop_percent)
                .map(Percent::get);
        }
        drop(turn);
        self.inspector_reads
            .keep_memory_files(live.session_id, read.memory_files.clone());
        for run in runs {
            let delivery = InboundDelivery::SessionRow {
                binding: DeliveryBinding {
                    binding_id: run.binding_id.clone(),
                    operation: None,
                },
                row: window_row(&read, Some(run.run_id)),
                content: None,
            };
            // A refused row is reported by the dispatch.
            let _filed =
                deliver_in_session_order(&*self.dispatch, &self.streams, live.session_id, delivery)
                    .await;
        }
    }
}

impl ClaudeSessionReads {
    // The reads of `live`'s session, begun afresh where they were another process's: a read
    // under way on an earlier process would read a process that is gone, and its openings, their
    // senders dropped, stop waiting.
    fn of_process<'sessions>(
        sessions: &'sessions mut HashMap<SessionId, Self>,
        live: &LiveClaudeSession,
    ) -> &'sessions mut Self {
        let reads = sessions
            .entry(live.session_id)
            .or_insert_with(|| Self::new(live));
        if reads.process != live.process_identity {
            *reads = Self::new(live);
        }
        reads
    }

    fn new(live: &LiveClaudeSession) -> Self {
        Self {
            process: live.process_identity,
            is_waiting_for_reply: live.is_new_conversation,
            last: None,
            reading_task: None,
            is_asked_again: false,
            waiting_runs: Vec::new(),
            opening_waits: Vec::new(),
            mid_turn_message: None,
        }
    }

    // Keeps `run` for the next read, once.
    fn wait_for_read(&mut self, run: Option<ClaudeBoundRun>) {
        if let Some(run) = run
            && !self.waiting_runs.contains(&run)
        {
            self.waiting_runs.push(run);
        }
    }
}

/// The row a turn too long for the window files on `run_id`: exceeded, with no counts.
pub(crate) fn claude_exceeded_window_row(
    session_id: SessionId,
    run_id: RunId,
) -> LateAppendableRow {
    LateAppendableRow::UsageContextWindowUpdated(UsageContextWindowUpdatedPayload {
        session_id,
        run_id: Some(run_id),
        window_used_tokens: None,
        window_max_tokens: None,
        window_source: ContextWindowSource::ProviderReported,
        exceeded: true,
        model_id: None,
        subagent_id: None,
        source_epoch: None,
        source_position: None,
    })
}

/// Ask this process for its context summary, preserving any refusal for the caller.
pub(crate) async fn request_claude_context_usage(
    channel: &dyn ClaudeProcessChannel,
) -> Result<Option<Box<RawValue>>, ClaudeSessionError> {
    Ok(channel
        .send_control_request(ClaudeControlRequest::GetContextUsage {
            detail: ClaudeContextUsageDetail::Summary,
        })
        .await?
        .response)
}

/// What a draft or opening learns before there is a live session to publish a reading for.
pub(crate) struct ClaudeDraftContext {
    /// The running model, with the window suffix where Claude Code names it.
    pub(crate) model: Option<String>,
    /// The catalog's window, before any cap.
    pub(crate) window: Option<SafeInt<1>>,
    /// The stops and the threshold in effect for this model.
    pub(crate) compaction: Option<SessionCompactionBound>,
}

/// Resolve a draft or new session against this process's declaration. Only an explicit
/// selection can stand in for a missing model in the context reply.
pub(crate) fn resolve_claude_model(
    declaration: &ClaudeInitializeDeclaration,
    context: Option<&ClaudeDraftContext>,
    requested: Option<&ProviderToken>,
    requested_window: Option<SafeInt<1>>,
) -> Result<ResolvedModel, ModelCatalogUnreadable> {
    let unreadable = |detail| ModelCatalogUnreadable {
        provider: DESCRIPTOR.provider_id(),
        reply_name: "get_context_usage",
        detail,
    };
    let model = context
        .and_then(|value| value.model.as_deref())
        .or_else(|| requested.map(ProviderToken::as_str))
        .ok_or_else(|| unreadable("no running model".to_owned()))?;
    let model_id = ProviderToken::new(claude_window_model_id(declaration, model))
        .map_err(|error| unreadable(format!("unreadable model id: {error}")))?;
    let window = context.and_then(|value| value.window);
    if let Some(selected) = requested
        && has_larger_window_mark(selected.as_str())
        && matches_marked_request(
            &claude_window_model_id(declaration, selected.as_str()),
            model_id.as_str(),
        )
    {
        return Ok(ResolvedModel {
            model_id: selected.clone(),
            larger_window: window.or(requested_window),
        });
    }
    let larger_window = window.filter(|_| has_larger_window_mark(model_id.as_str()));
    Ok(ResolvedModel {
        model_id,
        larger_window,
    })
}

/// Resolve a window's full id. Some builds list only the unmarked alias even when
/// the process accepts the marked one. An explicit variant row takes precedence.
pub(crate) fn claude_window_model_id(
    declaration: &ClaudeInitializeDeclaration,
    model: &str,
) -> String {
    let marked = has_larger_window_mark(model);
    let alias = if marked && declaration.offered_model(model).is_none() {
        without_larger_window_mark(model)
    } else {
        model
    };
    let mut full = claude_full_model_id(declaration, alias);
    if marked && !has_larger_window_mark(&full) {
        full.push_str(CLAUDE_LARGER_WINDOW_MARK);
    }
    full
}

/// Claude Code can report the base id for a marked request. Compare full ids only.
pub(super) fn matches_marked_request(requested: &str, running: &str) -> bool {
    has_larger_window_mark(requested)
        && without_larger_window_mark(requested) == without_larger_window_mark(running)
}

/// Reads the selected model and the same compaction stops the live session will use.
pub(crate) fn read_claude_draft_context(
    reply: Option<&RawValue>,
    selected: Option<CompactPercent>,
) -> Option<ClaudeDraftContext> {
    let reply = ClaudeContextReply::read_usage(reply)?;
    let mut compaction = reply
        .window()
        .and_then(|window| reply.compaction(window.get(), None));
    if let (Some(bound), Some(selected), Some(_)) = (
        &mut compaction,
        selected,
        count(reply.auto_compact_threshold.as_deref()),
    ) {
        CompactionSetting::apply(Some(CompactionSetting::Provider(selected)), bound);
    }
    Some(ClaudeDraftContext {
        window: count(reply.raw_max_tokens.as_deref()).and_then(SafeInt::new),
        model: reply.model.filter(|model| !model.is_empty()),
        compaction,
    })
}

impl ClaudeContextReply {
    fn read_usage(reply: Option<&RawValue>) -> Option<Self> {
        <Self as Lenient>::read(&mut serde_json::Deserializer::from_str(reply?.get()))
            .ok()
            .flatten()
    }

    fn window(&self) -> Option<SafeInt<1>> {
        SafeInt::new(count(self.max_tokens.as_deref()).or(count(self.raw_max_tokens.as_deref()))?)
    }

    fn rows(&self) -> &[ClaudeContextRow] {
        self.categories.as_ref().map_or(&[], |rows| &rows.0)
    }

    fn compaction(&self, window: u64, own_point: Option<u64>) -> Option<SessionCompactionBound> {
        // With no compaction point Claude Code does not compact, so the slider reaches the window.
        let top = own_point
            .or_else(|| count(self.auto_compact_threshold.as_deref()))
            .map_or(100.0, |threshold| share_percent(threshold, window));
        let top_stop_percent = Percent::new(top)?;
        let bottom_stop_percent =
            bottom_stop(self.rows(), window).and_then(|bottom| Percent::new(bottom.min(top)));
        Some(SessionCompactionBound {
            model_window_tokens: SafeInt::new(window)?,
            bound_percent: top_stop_percent,
            top_stop_percent,
            bottom_stop_percent,
            session_override: false,
        })
    }
}

/// `session_id`'s context reading from a `get_context_usage` `reply`: the used tokens against the
/// window (`maxTokens`, else `rawMaxTokens`), the top stop where Claude Code compacts, the bottom
/// stop the fixed start plus a tenth of the window, and the report's rows, each memory file the
/// person's own where `person_files` stand in for it; `None` for a reply that names no window.
fn compose_claude_context_read(
    session_id: SessionId,
    reply: Option<&RawValue>,
    person_files: ClaudePersonFiles<'_>,
    applied: ClaudeCompaction,
) -> Option<ClaudeContextRead> {
    let mut reply = ClaudeContextReply::read_usage(reply)?;
    if let Some(memory_files) = reply.memory_files.as_mut() {
        name_memory_files_as_person(&mut memory_files.0, person_files);
    }
    let window_tokens = match applied.figures {
        Some(figures) => SafeInt::new(figures.window_tokens)?,
        None => reply.window()?,
    };
    let window = window_tokens.get();
    let mut compaction =
        reply.compaction(window, applied.figures.map(|model| model.own_point_tokens))?;
    if applied.figures.is_some() {
        CompactionSetting::apply(applied.setting, &mut compaction);
    }
    let rows = reply.rows();
    let usage = count(reply.total_tokens.as_deref()).and_then(|used| {
        Some(SessionContextUsage {
            used_tokens: SafeInt::new(used)?,
            used_percent: Percent::new(share_percent(used, window))?,
            breakdown: SessionContextBreakdown::Buckets {
                categories: rows
                    .iter()
                    .filter_map(|row| context_category(row, &reply))
                    .collect(),
                cached_input_tokens: None,
                input_tokens: None,
                output_tokens: None,
                reasoning_tokens: None,
            },
        })
    });
    let memory_files = reply.memory_files.as_ref().map_or_else(Vec::new, |files| {
        files
            .0
            .iter()
            .filter_map(|file| FilesystemPath::new(file.path.clone()?).ok())
            .collect()
    });
    Some(ClaudeContextRead {
        reading: SessionContextReading {
            session_id,
            provider: DESCRIPTOR.provider_id(),
            window_tokens,
            compaction: Some(compaction),
            usage,
            // The readings' intake stamps the session's compacting state over it.
            is_compacting: false,
        },
        model: reply.model.filter(|model| !model.is_empty()),
        memory_files,
    })
}

/// The names a `get_context_usage` `reply` lists the session's tool-server tools under
/// (`mcpTools[].name`), the names Claude Code delivers them to its model under, in the reply's
/// order; none for a reply that lists none or does not read.
pub(crate) fn read_claude_delivered_tool_names(reply: Option<&RawValue>) -> Vec<String> {
    ClaudeContextReply::read_usage(reply)
        .and_then(|reply| reply.mcp_tools)
        .map_or_else(Vec::new, |tools| {
            tools
                .0
                .into_iter()
                .filter_map(|tool| tool.name.filter(|name| !name.is_empty()))
                .collect()
        })
}

/// A `get_context_usage` reply that names no window, so no compaction bound can be mapped on it.
#[derive(Debug, thiserror::Error)]
#[error("Claude Code's context report named no window to map the compaction bound on")]
pub(crate) struct ClaudeCompactionReplyUnread;

/// The figures Claude Code's compaction keys are mapped on, from a `get_context_usage` `reply` read
/// with neither key set, and the model's reply reserve and constant, in tokens; `None` for a reply
/// with no compaction point, where Claude Code's own settings keep the process from compacting.
/// Fails for a reply that is missing or names no window.
pub(crate) fn read_claude_compaction_figures(
    reply: Option<&RawValue>,
    reply_reserve_tokens: u64,
    constant_tokens: u64,
) -> Result<Option<ClaudeCompactionFigures>, ClaudeCompactionReplyUnread> {
    let reply = ClaudeContextReply::read_usage(reply).ok_or(ClaudeCompactionReplyUnread)?;
    let window = reply.window().ok_or(ClaudeCompactionReplyUnread)?.get();
    let Some(own_point_tokens) = count(reply.auto_compact_threshold.as_deref()) else {
        return Ok(None);
    };
    Ok(Some(ClaudeCompactionFigures {
        window_tokens: window,
        own_point_tokens,
        bottom_stop_percent: bottom_stop(reply.rows(), window),
        is_auto_source: reply.autocompact_source.as_deref() == Some("auto"),
        reply_reserve_tokens,
        constant_tokens,
    }))
}

// The bottom stop in percent of `window`: the fixed start the report's `rows` give plus a tenth of
// the window, rounded up; `None` where no fixed-start row reads.
fn bottom_stop(rows: &[ClaudeContextRow], window: u64) -> Option<f64> {
    let fixed_start = rows
        .iter()
        .filter(|row| {
            row.id
                .as_deref()
                .is_some_and(|id| CLAUDE_FIXED_START_ROWS.contains(&id))
        })
        .filter_map(|row| count(row.tokens.as_deref()))
        .reduce(u64::saturating_add)?;
    Some((share_percent(fixed_start, window) + BOTTOM_STOP_HEADROOM_PERCENT).ceil())
}

// `files`, each named as the person's own where `person_files` stand in for it, a file then named
// twice kept once with both counts: the person's `CLAUDE.md` under the one-line import of it that
// stands in for it where the system refuses a file link, whose tokens are theirs to read.
fn name_memory_files_as_person(
    files: &mut Vec<ClaudeNamedPart>,
    person_files: ClaudePersonFiles<'_>,
) {
    let mut named: Vec<ClaudeNamedPart> = Vec::with_capacity(files.len());
    for mut file in files.drain(..) {
        file.path = file.path.map(|path| person_files.name_as_person(&path));
        match named
            .iter_mut()
            .find(|held| held.path.is_some() && held.path == file.path)
        {
            Some(held) => held.tokens = add_counts(held.tokens.as_deref(), file.tokens.as_deref()),
            None => named.push(file),
        }
    }
    *files = named;
}

// The sum of two counts as a member, a count that does not read taken as none; `None` where
// neither reads.
fn add_counts(first: Option<&RawValue>, second: Option<&RawValue>) -> Option<Box<RawValue>> {
    let sum = match (count(first), count(second)) {
        (None, None) => return None,
        (first, second) => first.unwrap_or(0).saturating_add(second.unwrap_or(0)),
    };
    Some(RawValue::from_string(sum.to_string()).expect("a whole number is a JSON value"))
}

// One row of the report as a bucket, with the parts the report names for it.
fn context_category(
    row: &ClaudeContextRow,
    reply: &ClaudeContextReply,
) -> Option<SessionContextCategory> {
    let kind = match row.kind.as_deref()? {
        "used" => SessionContextCategoryKind::Used,
        "deferred" => SessionContextCategoryKind::Deferred,
        "buffer" => SessionContextCategoryKind::Buffer,
        "free" => SessionContextCategoryKind::Free,
        _ => return None,
    };
    let parts = match row.id.as_deref() {
        Some("system_prompt") => reply.system_prompt_sections.as_ref(),
        Some("system_tools") => reply.system_tools.as_ref(),
        Some("mcp_tools") => reply.mcp_tools.as_ref(),
        Some("custom_agents") => reply.agents.as_ref(),
        Some("memory_files") => reply.memory_files.as_ref(),
        Some("skills") => reply
            .skills
            .as_ref()
            .and_then(|skills| skills.skill_frontmatter.as_ref()),
        Some(_) | None => None,
    }
    .map(|parts| parts.0.iter().filter_map(context_part).collect());
    Some(SessionContextCategory {
        name: ComposedText::new(row.name.clone()?)?,
        tokens: SafeInt::new(count(row.tokens.as_deref())?)?,
        kind,
        parts,
    })
}

fn context_part(part: &ClaudeNamedPart) -> Option<SessionContextPart> {
    let name = part
        .name
        .clone()
        .or_else(|| part.path.clone())
        .or_else(|| part.agent_type.clone())?;
    Some(SessionContextPart {
        name: ComposedText::new(name)?,
        tokens: SafeInt::new(count(part.tokens.as_deref())?)?,
    })
}

// The context-window row of `read`, on `run_id`, exceeded where the used tokens reach the window.
fn window_row(read: &ClaudeContextRead, run_id: Option<RunId>) -> LateAppendableRow {
    let reading = &read.reading;
    let window_max_tokens = SafeInt::<0>::new(reading.window_tokens.get());
    let window_used_tokens = reading
        .usage
        .as_ref()
        .map(|usage| usage.used_tokens)
        .filter(|_| window_max_tokens.is_some());
    LateAppendableRow::UsageContextWindowUpdated(UsageContextWindowUpdatedPayload {
        session_id: reading.session_id,
        run_id,
        window_used_tokens,
        window_max_tokens: window_max_tokens.filter(|_| window_used_tokens.is_some()),
        window_source: ContextWindowSource::ProviderReported,
        exceeded: window_used_tokens.is_some_and(|used| used.get() >= reading.window_tokens.get()),
        model_id: read
            .model
            .clone()
            .and_then(|model| FreeFormText::new(model).ok()),
        subagent_id: None,
        source_epoch: None,
        source_position: None,
    })
}

// A member's whole count; anything else reads as absent.
fn count(member: Option<&RawValue>) -> Option<u64> {
    member.and_then(|member| serde_json::from_str::<u64>(member.get()).ok())
}
